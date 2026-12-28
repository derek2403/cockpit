//! Going back always keeps the source chat. Only an explicit checkpoint
//! enables the file choices.
use crate::{
    api,
    format::plural,
    route::encode,
    state::{Cockpit, use_cockpit},
};
use leptos::{html, prelude::*};
use protocol::Rewind;
use wasm_bindgen_futures::spawn_local;

#[derive(Clone)]
struct Undo {
    folder: String,
    original: String,
    target: String,
    token: String,
}

#[derive(Clone, Copy, Default)]
pub struct History {
    open: RwSignal<bool>,
    busy: RwSignal<bool>,
    error: RwSignal<String>,
    note: RwSignal<String>,
    excerpt: RwSignal<String>,
    item: StoredValue<Option<String>>,
    preview: RwSignal<Option<Rewind>>,
    undo: RwSignal<Option<Undo>>,
}

impl History {
    fn reset(self) {
        self.note.set(String::new());
        self.error.set(String::new());
        self.preview.set(None);
        self.item.set_value(None);
        self.open.set(true);
    }
    fn request(self, cockpit: Cockpit, action: &'static str) {
        if self.busy.get_untracked() {
            return;
        }
        let route = cockpit.route.get_untracked();
        let (Some(folder), Some(session)) = (route.folder.clone(), route.session.clone()) else {
            return;
        };
        let mut original = session;
        let mut token = self.preview.get_untracked().map(|p| p.token);
        if action == "undo" {
            let Some(undo) = self
                .undo
                .get_untracked()
                .filter(|u| u.target == original && u.folder == folder)
            else {
                return;
            };
            original = undo.original;
            if undo.token.is_empty() {
                self.open.set(false);
                self.undo.set(None);
                cockpit.navigate(folder, Some(original), false);
                return;
            }
            token = Some(undo.token);
        }
        let settings = cockpit.settings.get_value();
        let path = format!("/api/sessions/{}/rewind", encode(&original));
        let body=serde_json::json!({"folder":folder,"action":action,"item":self.item.get_value(),"token":token}).to_string();
        self.busy.set(true);
        self.error.set(String::new());
        spawn_local(async move {
            let result =
                api::exchange::<Rewind>(&settings, "POST", &path, Some(body), 90_000).await;
            if self.busy.try_set(false).is_some() {
                return;
            }
            let here = cockpit.route.try_get_untracked() == Some(route.clone());
            match result {
                Ok(data) => match action {
                    "preview" => {
                        if here {
                            self.preview.set(Some(data))
                        }
                    }
                    "save" => self.note.set(format!(
                        "Checkpoint saved for {} before your next prompt.",
                        plural(data.files.len() as u32, "file")
                    )),
                    _ => {
                        let target = if action == "undo" {
                            original.clone()
                        } else {
                            data.session.unwrap_or_else(|| original.clone())
                        };
                        self.preview.set(None);
                        if action == "undo" {
                            self.undo.set(None);
                            self.open.set(false);
                        } else {
                            self.undo.set(Some(Undo {
                                folder: folder.clone(),
                                original,
                                target: target.clone(),
                                token: data.token,
                            }));
                            self.note.set("Done. The original chat is still available. You can undo this change from This chat.".into());
                        }
                        if here && route.session.as_ref() != Some(&target) {
                            cockpit.navigate(folder.clone(), Some(target), false);
                            cockpit.refresh_sessions();
                        }
                        cockpit.changes.run_finished(cockpit, &folder);
                    }
                },
                Err(error) => {
                    cockpit.check(&error);
                    self.error.set(error.message());
                }
            }
        });
    }
}

#[component]
pub fn GoBack(key: u64, excerpt: String) -> impl IntoView {
    let cockpit = use_cockpit();
    let history = expect_context::<History>();
    view! {
        <button type="button" class="go-back" disabled=history.busy on:click=move |_|{
            history.reset();
            history.excerpt.set(excerpt.clone());
            let Some(item)=cockpit.chat.get_value().and_then(|c|c.item_id(key)) else{return history.error.set("Wait for this prompt to be saved, then reopen the chat.".into())};
            history.item.set_value(Some(item));
            history.request(cockpit,"preview");
        }>"Go back"</button>
    }
}

#[component]
fn UndoButton() -> impl IntoView {
    let cockpit = use_cockpit();
    let history = expect_context::<History>();
    let available = move || {
        history.undo.with(|u| {
            u.as_ref().is_some_and(|u| {
                cockpit.route.with(|r| {
                    r.folder.as_ref() == Some(&u.folder) && r.session.as_ref() == Some(&u.target)
                })
            })
        })
    };
    view! {
        <Show when=available>
            <button type="button" class="button" disabled=history.busy on:click=move |_|{
                history.reset();
                history.request(cockpit,"undo");
            }>"Undo go back"</button>
        </Show>
    }
}

#[component]
pub fn Checkpoint() -> impl IntoView {
    let cockpit = use_cockpit();
    let history = expect_context::<History>();
    view! {
        <button type="button" class="button" disabled=history.busy on:click=move |_|{
            history.reset();
            history.request(cockpit,"save");
        }>"Save file checkpoint"</button>
        <p class="group-note">{format!("Save tracked text files privately on {} before the next prompt. Skips hidden, ignored, known sensitive and large files.", crate::host::current().this)}</p>
        <UndoButton />
    }
}

#[component]
pub fn Dialog() -> impl IntoView {
    let cockpit = use_cockpit();
    let history = expect_context::<History>();
    let dialog = NodeRef::<html::Dialog>::new();
    let scope = RwSignal::new("chat");
    Effect::new(move || {
        let Some(dialog) = dialog.get() else { return };
        if history.open.get() {
            scope.set("chat");
            if !dialog.open() {
                crate::dom::show_modal(&dialog);
            }
        } else if dialog.open() {
            dialog.close();
        }
    });
    view! {
        <dialog class="dialog go-back-dialog" node_ref=dialog aria-label="Go back"
            on:cancel=move |e:web_sys::Event|if history.busy.get_untracked(){e.prevent_default()}
            on:close=move |_|history.open.set(false)>
            <div class="dialog-head"><h2>"Go back"</h2></div>
            {move || history.preview.get().map(|preview|{
                let files=preview.files;
                view!{
                    <p>"Before this prompt"</p>
                    <p class="excerpt">{history.excerpt}</p>
                    <fieldset>
                        <legend>"Restore"</legend>
                        {["chat","files","both"].into_iter().filter(|k|*k=="chat"||!files.is_empty()).map(|key|view!{
                            <label><input type="radio" name="restore" prop:checked=move ||scope.get()==key on:change=move |_|scope.set(key) />
                                {match key{"chat"=>"Chat","files"=>"Files",_=>"Both"}}</label>
                        }).collect_view()}
                    </fieldset>
                    <Show when=move ||scope.get()!="files">
                        <p>{plural(preview.count as u32,"message")}" set aside in the original chat. Continue in a new chat."</p>
                    </Show>
                    {if files.is_empty(){view!{
                        <p class="group-note">"No file changes available. Save a file checkpoint in This chat before a prompt to restore tracked text files."</p>
                    }.into_any()}else{view!{
                        <p>{plural(files.len() as u32,"file")}" available to restore"</p>
                        <ul>{files.into_iter().map(|path|view!{<li>{path}</li>}).collect_view()}</ul>
                        <Show when=move ||scope.get()!="chat">
                            <p>"Current contents will be backed up first. Only the listed files will change. You can undo this."</p>
                        </Show>
                    }.into_any()}}
                }
            })}
            <p role="alert">{history.error}</p>
            <p role="status">{move ||if history.busy.get(){"Working…".into()}else{history.note.get()}}</p>
            <div class="rewind-actions">
                <button type="button" class="button" disabled=history.busy on:click=move |_|history.open.set(false)>
                    {move ||if history.preview.with(Option::is_some){"Cancel"}else{"Close"}}
                </button>
                <Show when=move ||history.preview.with(Option::is_some)>
                    <button type="button" class="button is-primary" disabled=history.busy on:click=move |_|history.request(cockpit,scope.get_untracked())>"Go back"</button>
                </Show>
                <Show when=move ||history.note.with(|note|note.starts_with("Done"))><UndoButton /></Show>
            </div>
        </dialog>
    }
}
