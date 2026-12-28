//! Sending files to the Mac, one after the other. That goes on while the section is closed.

use std::cell::RefCell;
use std::sync::Arc;

use js_sys::Promise;
use leptos::prelude::*;
use protocol::{ApiError, MAX_FILE_UPLOAD, StoredFile};
use send_wrapper::SendWrapper;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{Blob, ProgressEvent, XmlHttpRequest};

use super::Files;
use crate::dom::{page_origin, sleep};
use crate::format;
use crate::icons::{Glyph, Icon};
use crate::route::encode;
use crate::settings::Settings;

#[derive(Debug, Clone, PartialEq)]
enum Stage {
    Waiting,
    /// In percent.
    Sending(u8),
    /// The name it got.
    Done(String),
    Failed(String),
}

#[derive(Clone)]
struct Job(Arc<JobData>);

struct JobData {
    id: u32,
    name: String,
    folder: String,
    file: SendWrapper<Blob>,
    stage: ArcRwSignal<Stage>,
    /// To be able to stop it.
    request: SendWrapper<RefCell<Option<XmlHttpRequest>>>,
}

impl std::ops::Deref for Job {
    type Target = JobData;
    fn deref(&self) -> &JobData {
        &self.0
    }
}

impl Job {
    fn is_busy(&self) -> bool {
        self.stage
            .with(|stage| matches!(stage, Stage::Waiting | Stage::Sending(_)))
    }
}

#[derive(Clone, Copy)]
pub struct Uploads {
    jobs: RwSignal<Vec<Job>>,
    last_id: StoredValue<u32>,
    running: StoredValue<bool>,
}

impl Uploads {
    pub fn new() -> Self {
        Self {
            jobs: RwSignal::new(Vec::new()),
            last_id: StoredValue::new(0),
            running: StoredValue::new(false),
        }
    }

    pub fn is_busy(self) -> bool {
        self.jobs.with(|jobs| jobs.iter().any(Job::is_busy))
    }

    pub fn add(self, files: Files, folder: &str, chosen: Vec<(String, Blob)>) {
        let new = chosen.into_iter().map(|(name, file)| {
            self.last_id.update_value(|id| *id += 1);
            let stage = if file.size() > MAX_FILE_UPLOAD as f64 {
                let most = MAX_FILE_UPLOAD >> 30;
                Stage::Failed(format!("Larger than {most} GB"))
            } else {
                Stage::Waiting
            };
            Job(Arc::new(JobData {
                id: self.last_id.get_value(),
                name,
                folder: folder.to_owned(),
                file: SendWrapper::new(file),
                stage: ArcRwSignal::new(stage),
                request: SendWrapper::new(RefCell::new(None)),
            }))
        });
        let new: Vec<_> = new.collect();
        self.jobs.update(|jobs| jobs.extend(new));
        if !self.running.get_value() {
            self.running.set_value(true);
            spawn_local(async move {
                while let Some(job) = self.next() {
                    self.run(files, job).await;
                }
                self.running.try_set_value(false);
            });
        }
    }

    fn next(self) -> Option<Job> {
        let jobs = self.jobs.try_get_untracked()?;
        let mut jobs = jobs.into_iter();
        jobs.find(|job| job.stage.get_untracked() == Stage::Waiting)
    }

    async fn run(self, files: Files, job: Job) {
        let Some(settings) = files.cockpit.settings.try_get_value() else {
            return;
        };
        job.stage.set(Stage::Sending(0));
        let result = send(&settings, &job).await;
        if self.jobs.is_disposed() {
            return;
        }
        match result {
            Ok(name) => {
                job.stage.set(Stage::Done(name));
                files.refresh(&job.folder);
                spawn_local(async move {
                    sleep(4_000).await;
                    self.remove(job.id);
                });
            }
            Err(reason) => job.stage.set(Stage::Failed(reason)),
        }
    }

    fn remove(self, id: u32) {
        self.jobs.try_update(|jobs| jobs.retain(|job| job.id != id));
    }

    fn cancel(self, job: &Job) {
        let request = job.request.borrow_mut().take();
        self.remove(job.id);
        // Else it would still get its turn.
        job.stage.set(Stage::Failed("Stopped".into()));
        if let Some(request) = request {
            let _ = request.abort();
        }
    }
}

/// `fetch` cannot report progress. The browser reads the file as it goes.
async fn send(settings: &Settings, job: &Job) -> Result<String, String> {
    let broken = |_: JsValue| "The browser could not send it".to_owned();
    let request = XmlHttpRequest::new().map_err(broken)?;
    let url = format!(
        "{}/api/files/upload?path={}&name={}",
        settings.origin(&page_origin()),
        encode(&job.folder),
        encode(&job.name)
    );
    request.open("POST", &url).map_err(broken)?;
    request
        .set_request_header("Authorization", &format!("Bearer {}", settings.token))
        .map_err(broken)?;
    let stage = job.stage.clone();
    let on_progress = Closure::<dyn Fn(ProgressEvent)>::new(move |event: ProgressEvent| {
        if event.length_computable() && event.total() > 0.0 {
            let percent = (100.0 * event.loaded() / event.total()).clamp(0.0, 100.0) as u8;
            if stage.with_untracked(|stage| matches!(stage, Stage::Sending(_))) {
                stage.set(Stage::Sending(percent));
            }
        }
    });
    if let Ok(target) = request.upload() {
        target.set_onprogress(Some(on_progress.as_ref().unchecked_ref()));
    }
    // Fires however the request ends.
    let over = Promise::new(&mut |resolve, _| request.set_onloadend(Some(&resolve)));
    job.request.replace(Some(request.clone()));
    request
        .send_with_opt_blob(Some(&job.file))
        .map_err(broken)?;
    let _ = JsFuture::from(over).await;
    if job.request.borrow_mut().take().is_none() {
        return Err("Stopped".into());
    }

    let body = request.response_text().ok().flatten().unwrap_or_default();
    match request.status().unwrap_or_default() {
        201 => Ok(serde_json::from_str(&body).map_or(job.name.clone(), |s: StoredFile| s.name)),
        0 => Err("The connection broke off, or this is a folder".into()),
        404 => Err(format!(
            "cockpit on {} is too old for this",
            crate::host::current().name
        )),
        status => Err(serde_json::from_str(&body).map_or(
            format!(
                "{} answered with status {status}",
                crate::host::current().subject
            ),
            |e: ApiError| e.error,
        )),
    }
}

#[component]
pub fn UploadTray(uploads: Uploads) -> impl IntoView {
    view! {
        <Show when=move || uploads.jobs.with(|jobs| !jobs.is_empty())>
            <ul class="uploads" aria-label="Uploads">
                <For each=move || uploads.jobs.get() key=|job| job.id let:job>
                    <JobView uploads=uploads job=job />
                </For>
            </ul>
        </Show>
    }
}

#[component]
fn JobView(uploads: Uploads, job: Job) -> impl IntoView {
    let (stage, busy) = (job.stage.clone(), job.clone());
    let percent = {
        let stage = stage.clone();
        move || match stage.get() {
            Stage::Sending(percent) => percent,
            Stage::Done(_) => 100,
            _ => 0,
        }
    };
    let state = {
        let (stage, name, size) = (stage.clone(), job.name.clone(), job.file.size());
        move || match stage.get() {
            Stage::Waiting => "Waiting".to_owned(),
            // All is sent, and the Mac still has to answer.
            Stage::Sending(100) => "Saving\u{2026}".into(),
            Stage::Sending(percent) => format!("{percent}% of {}", format::size(size as u64)),
            Stage::Done(stored) if stored != name => format!("Saved as {stored}"),
            Stage::Done(_) => "Saved".into(),
            Stage::Failed(reason) => reason,
        }
    };
    let is_failed = move || stage.with(|stage| matches!(stage, Stage::Failed(_)));
    let name = job.name.clone();
    let title = job.name.clone();
    let label = {
        let (busy, name) = (busy.clone(), job.name.clone());
        move || {
            let verb = if busy.is_busy() { "Cancel" } else { "Dismiss" };
            format!("{verb} {name}")
        }
    };
    let bar = percent.clone();
    view! {
        <li class="upload" class:is-failed=is_failed>
            <span class="upload-name" title=title>{name.clone()}</span>
            <span class="upload-state">{state}</span>
            <button type="button" class="icon-button" aria-label=label.clone() title=label on:click=move |_| uploads.cancel(&busy)>
                <Icon glyph=Glyph::Close />
            </button>
            <div class="upload-bar" role="progressbar" aria-label=name aria-valuemin="0" aria-valuemax="100" aria-valuenow=move || percent().to_string()>
                <i style:transform=move || format!("scaleX({})", f64::from(bar()) / 100.0)></i>
            </div>
        </li>
    }
}
