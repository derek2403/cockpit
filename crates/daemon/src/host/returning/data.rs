//! Keep conflict files outside the extensions scanned as live chats and
//! state stores. Publish them through the same resumable exchange journal.
use super::*;
use crate::safe_fs;
use install::{Exchange, Snapshot, clone_to, inode};
use review::Item;
use std::{
    cmp::Ordering,
    collections::BTreeSet,
    io::{BufReader, Read, Write},
    sync::Arc,
};

type Decision = (Item, Vec<Exchange>);

pub(super) async fn prepare(
    home: &Path,
    source: &Path,
    part: &Part,
    snapshot: &Arc<Snapshot>,
) -> Result<Decision, ApiFailure> {
    let (home, source, part, snapshot) = (
        home.to_owned(),
        source.to_owned(),
        part.clone(),
        snapshot.clone(),
    );
    blocking(move || match &part {
        Part::Chat(path) => chat(&home, &source, &snapshot, path),
        Part::State(path) => state(&home, &source, path),
        Part::Codex => codex(&home, &source, &snapshot),
        Part::Project(_) => unreachable!(),
    })
    .await?
    .map_err(failed)
}

fn scratch(source: &Path) -> PathBuf {
    source.parent().unwrap().join(Uuid::new_v4().to_string())
}

fn sibling(path: &Path, side: &str) -> PathBuf {
    let name = path.file_name().unwrap().to_string_lossy();
    let id = Uuid::new_v4();
    if name.len() > 190 {
        path.with_file_name(format!("{side}-{id}.backup"))
    } else {
        path.with_file_name(format!("{name}.{side}-{id}.backup"))
    }
}

// Compare the entire shorter file including whitespace, line endings and
// any unterminated last record. No parsing or re-serialization here.
fn prefix(mac: &Path, server: &Path) -> io::Result<Option<Ordering>> {
    let mut a = safe_fs::open(mac)?;
    let mut b = safe_fs::open(server)?;
    let (local, remote) = (a.metadata()?, b.metadata()?);
    if !local.is_file() || !remote.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut left = local.len().min(remote.len());
    let mut x = [0; 8192];
    let mut y = [0; 8192];
    while left > 0 {
        let n = left.min(x.len() as u64) as usize;
        a.read_exact(&mut x[..n])?;
        b.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            return Ok(None);
        }
        left -= n as u64;
    }
    Ok(Some(local.len().cmp(&remote.len())))
}

fn chat(home: &Path, source: &Path, snapshot: &Snapshot, path: &Path) -> io::Result<Decision> {
    let mac = home.join(path);
    let server = source.join(path);
    if inode(&server)?.is_none() {
        let action = if inode(&mac)?.is_none() {
            "Deleted on both hosts."
        } else {
            "Deleted on the server. Kept the Mac chat."
        };
        return Ok((Item::new(action), vec![]));
    }
    let mut changes = vec![];
    let mut item = if inode(&mac)?.is_none() {
        Item::new("Deleted on the Mac. Restored the server chat.")
    } else {
        match prefix(&mac, &server)? {
            Some(Ordering::Equal) => return Ok((Item::new("Identical on both hosts."), changes)),
            Some(Ordering::Greater) => {
                let mut item = Item::new("Kept the longer Mac chat.");
                item.incoming(home, source, &Part::Chat(path.to_owned()));
                return Ok((item, changes));
            }
            Some(Ordering::Less) => Item::new("Continued with the longer server chat."),
            None => {
                let raw = sibling(path, "mac");
                let md = raw.with_extension("md");
                let copy = scratch(source);
                clone_to(&mac, &copy)?;
                let text = crate::markdown::claude(&copy, true)?;
                let temp = scratch(source);
                let mut file = safe_fs::create_new(&temp, 0o600)?;
                if text.is_empty() {
                    // Even a log of only unrecognized records has a readable export.
                    writeln!(file, "# Saved Mac chat\n\n```jsonl")?;
                    io::copy(&mut safe_fs::open(&copy)?, &mut file)?;
                    writeln!(file, "\n```")?;
                } else {
                    file.write_all(text.as_bytes())?;
                }
                file.sync_all()?;
                let mut item = Item::new("Both chats diverged. Continued with the server chat.");
                item.locations
                    .push(format!("Mac original — ~/{}", raw.display()));
                item.locations
                    .push(format!("Markdown — ~/{}", md.display()));
                item.download(md.clone());
                changes.push(Exchange::publish(raw, copy)?);
                changes.push(Exchange::publish(md, temp)?);
                item
            }
        }
    };
    // If publication is interrupted, finish the two sidecars before the swap.
    let install = snapshot.stage(home, source, &Part::Chat(path.to_owned()))?;
    if changes.is_empty() {
        item.backups(home, &install);
    }
    changes.extend(install);
    Ok((item, changes))
}

fn state(home: &Path, source: &Path, path: &Path) -> io::Result<Decision> {
    let mac = home.join(path);
    let server = source.join(path);
    let local = inode(&mac)?.is_some();
    let remote = inode(&server)?.is_some();
    let mut item = Item::new(match (local, remote) {
        (true, true) => "Kept the Mac file and saved the server file beside it.",
        (true, false) => "Deleted on the server. Kept the Mac file.",
        (false, true) => "Kept the Mac deletion and saved the server file separately.",
        (false, false) => "Deleted on both hosts.",
    });
    if path.starts_with(".cockpit") && path.extension().is_some_and(|s| s == "json") {
        let read = |file: &Path| -> io::Result<Value> {
            Ok(serde_json::from_reader(BufReader::new(safe_fs::open(
                file,
            )?))?)
        };
        let a = local.then(|| read(&mac)).transpose()?;
        let b = remote.then(|| read(&server)).transpose()?;
        differences("", a.as_ref(), b.as_ref(), &mut item.entries);
        if item.entries.is_empty() && local && remote {
            item.action =
                "Same JSON on both hosts. Kept the Mac file and saved the server bytes.".into();
        }
    }
    let mut changes = vec![];
    if remote {
        let rel = sibling(path, "server");
        let copy = scratch(source);
        clone_to(&server, &copy)?;
        item.locations
            .push(format!("Server file — ~/{}", rel.display()));
        changes.push(Exchange::publish(rel, copy)?);
    }
    Ok((item, changes))
}

// JSON Pointer paths identify differing entries without sending their
// values (prompts, conversation text, etc.) to the result page.
fn differences(path: &str, a: Option<&Value>, b: Option<&Value>, out: &mut Vec<String>) {
    match (a, b) {
        (Some(Value::Object(x)), Some(Value::Object(y))) => {
            for key in x.keys().chain(y.keys()).collect::<BTreeSet<_>>() {
                let escaped = key.replace('~', "~0").replace('/', "~1");
                differences(&format!("{path}/{escaped}"), x.get(key), y.get(key), out);
            }
        }
        (Some(Value::Array(x)), Some(Value::Array(y))) => {
            for i in 0..x.len().max(y.len()) {
                differences(&format!("{path}/{i}"), x.get(i), y.get(i), out);
            }
        }
        _ if a == b => (),
        _ => {
            let change = if a.is_none() {
                "server only"
            } else if b.is_none() {
                "Mac only"
            } else {
                "changed"
            };
            let key = if path.is_empty() { "Entire file" } else { path };
            out.push(format!("{key} — {change}"));
        }
    }
}

fn codex(home: &Path, source: &Path, snapshot: &Snapshot) -> io::Result<Decision> {
    let mut item = Item::new(
        "Kept Mac threads and databases together. Server changes are available separately.",
    );
    item.incoming(home, source, &Part::Codex);
    let saved = source
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("base/files");
    let thread = |p: &Path| {
        (p.starts_with(".codex/sessions") || p.starts_with(".codex/archived_sessions"))
            && p.extension().is_some_and(|ext| ext == "jsonl")
    };
    for (path, entry) in &snapshot.server.files {
        if entry.0 != 'f' || !path.starts_with(".codex") {
            continue;
        }
        let change = if let Some(base) = snapshot.base.files.get(path) {
            if base.4 == entry.4
                || (thread(path)
                    && entry.3 < base.3
                    && compare::same(
                        source,
                        &saved,
                        path,
                        base,
                        &source.join(path).symlink_metadata()?,
                    )?)
            {
                continue;
            }
            "changed on the server"
        } else {
            "added on the server"
        };
        item.entries.push(format!("{} — {change}", path.display()));
        if thread(path) {
            item.download(source.strip_prefix(home).unwrap().join(path));
        }
    }
    for (path, entry) in &snapshot.base.files {
        if entry.0 == 'f' && path.starts_with(".codex") && !snapshot.server.files.contains_key(path)
        {
            item.entries
                .push(format!("{} — deleted on the server", path.display()));
        }
    }
    Ok((item, vec![]))
}
