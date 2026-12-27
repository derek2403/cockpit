use super::*;
use protocol::PlanNote;

#[component]
pub(super) fn Memory(room: Room) -> impl IntoView {
    let notes = Memo::new(move |_| {
        room.plan
            .with(|p| p.as_ref().map(|p| p.memory.clone()).unwrap_or_default())
    });
    let editing = room.editing;
    let field = NodeRef::<html::Textarea>::new();
    let cancel = move || {
        editing.set(false);
        room.note.set(String::new());
        room.source.set(None);
    };
    let length = move || room.note.with(|t| t.trim().chars().count());
    let disabled = move || room.busy.get() || !(1..=1500).contains(&length());
    let save = move |_| {
        room.submit(
            PlanAction::Remember {
                id: room.id.get_value(),
                text: room.note.get_untracked(),
                message_id: room.source.get_untracked(),
            },
            cancel,
        );
    };
    let scroll = NodeRef::<html::Div>::new();
    Effect::new(move || {
        if editing.get()
            && let Some(el) = field.get()
        {
            if let Some(scroll) = scroll.get_untracked() {
                scroll.set_scroll_top(0);
            }
            let _ = el.focus();
        }
    });
    view! {
        <aside class="plan-notes" aria-label="Project memory">
            <div class="plan-bar">
                <h2><Icon glyph=Glyph::Pin/>"Project memory"</h2>
                <button class="icon-button plan-return" aria-label="Back to planning chat" on:click=move |_|room.memory.set(false)>
                    <Icon glyph=Glyph::Close/>
                </button>
            </div>
            <div class="plan-list" node_ref=scroll>
                <p>"Leads save decisions here. Recent notes are shared with every cluster in this project."</p>
                <Show when=move||editing.get() fallback=move||view!{
                    <button class="button" on:click=move |_|editing.set(true)>
                        <Icon glyph=Glyph::Plus/>"Add note"
                    </button>
                }>
                    <div class="plan-editor">
                        <textarea aria-label="Project note" placeholder="What should other clusters know?" rows="5" node_ref=field
                            bind:value=room.note readonly=room.busy></textarea>
                        <span class:over=move||{ length() > 1500 }>{length}" / 1500"</span>
                        <button class="button is-quiet" disabled=room.busy on:click=move |_|cancel()>"Cancel"</button>
                        <button class="button is-primary" disabled=disabled on:click=save>"Save"</button>
                    </div>
                </Show>
                <For each=move||notes.get().into_iter().rev() key=|n|n.id.clone() let:note>
                    <Note room=room note=note/>
                </For>
            </div>
        </aside>
    }
}

#[component]
fn Note(room: Room, note: PlanNote) -> impl IntoView {
    let confirm = RwSignal::new(false);
    let remove = move |_| {
        room.submit(
            PlanAction::Forget {
                id: room.id.get_value(),
                note_id: note.id.clone(),
            },
            || {},
        );
    };
    view! {
        <article class="plan-note">
            <p>{note.text}</p>
            <div>
                <span><b>{note.author}</b>" · "{note.task}<br/>{dom::local_minute(note.at_ms as u64)}</span>
                <button class="icon-button" aria-label="Delete project note" title="Delete project note"
                    on:click=move |_|confirm.set(true)><Icon glyph=Glyph::Trash/></button>
            </div>
            <div class="plan-confirm" hidden=move||!confirm.get()>
                <span>"Delete note?"</span>
                <button class="button" disabled=room.busy on:click=move |_|confirm.set(false)>"Cancel"</button>
                <button class="button" disabled=room.busy on:click=remove>"Delete"</button>
            </div>
        </article>
    }
}
