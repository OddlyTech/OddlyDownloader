//! Dialog state is created once per opening; form input never enters logs.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Selectable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputState},
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, Focusable as _, IntoElement,
    ParentElement as _, Render, Styled as _, Subscription, Window, div, prelude::*, px,
};
use od_core::checksum::HashAlgorithm;
use od_core::creation::{CreationChoice, NameConflict, NameConflictDefault};
use od_core::model::{NewTask, TaskOptions};
use od_core::preview::{ProbeRequest, SourcePreview};
use od_core::protocol::{Command, Response};
use od_core::secrets::RequestHeaders;

use crate::desktop::{Controller, Reply, command_error_key};
use crate::localization::Localizer;

#[path = "forms/conflict.rs"]
mod conflict;

mod response_name;
pub(crate) use response_name::{maybe_open_response_name, open_response_name};
mod credentials;
mod request;

fn dialog_title(
    strings: &Localizer,
    title: &str,
    pending: bool,
    form: Entity<NewForm>,
) -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .child(div().flex_1().child(strings.text(title)))
        .child(
            Button::new("dialog-close")
                .small()
                .ghost()
                .icon(IconName::Close)
                .accessibility_label(strings.text("action-close"))
                .disabled(pending)
                .on_click(move |_, window, cx| {
                    form.update(cx, |form, cx| form.close(window, cx));
                }),
        )
        .into_any_element()
}

pub(crate) fn open_new(controller: Entity<Controller>, window: &mut Window, cx: &mut App) {
    if window.has_active_dialog(cx) {
        return;
    }
    let strings = controller.read(cx).strings.clone();
    let form = cx.new(|cx| NewForm::new(controller, window, cx));
    let first_focus = Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        if first_focus.replace(false) {
            form.read(cx).url.focus_handle(cx).focus(window, cx);
        }
        let confirm = form.clone();
        let cancel = form.clone();
        dialog
            .title(dialog_title(
                &strings,
                if form.read(cx).conflict.is_some() {
                    "new-conflict-title"
                } else {
                    "new-title"
                },
                form.read(cx).pending.is_some(),
                form.clone(),
            ))
            .w(px(570.))
            .overlay_closable(false)
            .close_button(false)
            .on_ok(move |_, window, cx| {
                confirm.update(cx, |form, cx| form.submit(window, cx));
                false
            })
            .on_cancel(move |_, window, cx| {
                cancel.update(cx, |form, cx| form.prepare_close(window, cx))
            })
            .child(form.clone())
    });
}

struct NewForm {
    controller: Entity<Controller>,
    strings: Rc<Localizer>,
    url: Entity<InputState>,
    directory: Entity<InputState>,
    name: Entity<InputState>,
    connections: Entity<InputState>,
    category_id: Option<i64>,
    source_revision: u64,
    source_value: String,
    source_headers: Option<RequestHeaders>,
    source_options: Option<TaskOptions>,
    request_notice: Option<&'static str>,
    advanced: bool,
    headers: Vec<request::HeaderField>,
    next_header_id: usize,
    checksum_algorithm: Option<HashAlgorithm>,
    checksum: Entity<InputState>,
    connected: bool,
    probing: Option<(u64, u64)>,
    preview: Option<SourcePreview>,
    start: bool,
    pending: Option<u64>,
    submitted: Option<NewTask>,
    conflict: Option<NameConflict>,
    remember_numbering: bool,
    error: Option<&'static str>,
    _subscriptions: Vec<Subscription>,
}

fn input(
    value: String,
    placeholder: String,
    window: &mut Window,
    cx: &mut App,
) -> Entity<InputState> {
    cx.new(|cx| {
        InputState::new(window, cx)
            .default_value(value)
            .placeholder(placeholder)
    })
}

fn editable_field(
    id: &'static str,
    key: &'static str,
    value: &Entity<InputState>,
    strings: &Localizer,
    disabled: bool,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(div().text_sm().child(strings.text(key)))
        .child(
            Input::new(value)
                .id(id)
                .aria_label(strings.text(key))
                .disabled(disabled)
                .w_full(),
        )
        .into_any_element()
}

impl NewForm {
    fn new(controller: Entity<Controller>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let data = controller.read(cx);
        let strings = data.strings.clone();
        let directory = data
            .download_dir
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        let connections = data.settings.connections.unwrap_or(0).to_string();
        let connected = data.connected;
        let subscription = cx.subscribe_in(
            &controller,
            window,
            |form: &mut Self, _, reply: &Reply, window, cx| {
                form.sync_source(window, cx);
                if let Some((id, revision)) = form.probing
                    && id == reply.id
                {
                    form.probing = None;
                    if revision == form.source_revision {
                        match &reply.result {
                            Ok(Response::SourcePreview { preview }) => {
                                form.name.update(cx, |name, cx| {
                                    name.set_placeholder(preview.file_name.clone(), window, cx);
                                });
                                form.preview = Some(preview.clone());
                            }
                            Err(error) => form.error = Some(command_error_key(*error)),
                            _ => form.error = Some("error-invalid-request"),
                        }
                    }
                    cx.notify();
                    return;
                }
                if form.pending == Some(reply.id) {
                    form.pending = None;
                    match &reply.result {
                        Ok(Response::Task { .. }) => form.close(window, cx),
                        Ok(Response::NameConflict { conflict }) => {
                            form.conflict = Some(conflict.clone());
                            form.remember_numbering = false;
                        }
                        Err(error) => {
                            form.submitted = None;
                            form.error = Some(command_error_key(*error));
                        }
                        _ => {
                            form.submitted = None;
                            form.error = Some("error-invalid-request");
                        }
                    }
                    cx.notify();
                }
            },
        );
        let url = input(
            String::new(),
            strings.text("new-url-placeholder"),
            window,
            cx,
        );
        let source_subscription = cx.observe_in(&url, window, |form: &mut Self, _, window, cx| {
            form.sync_source(window, cx)
        });
        let connections = input(connections, String::new(), window, cx);
        let checksum = input(String::new(), String::new(), window, cx);
        let mut subscriptions = vec![subscription, source_subscription];
        for field in [&connections, &checksum] {
            subscriptions.push(
                cx.observe_in(field, window, |form: &mut Self, _, window, cx| {
                    form.sync_source(window, cx);
                }),
            );
        }
        subscriptions.push(cx.observe_in(
            &controller,
            window,
            |form: &mut Self, controller, window, cx| {
                let connected = controller.read(cx).connected;
                if form.connected && !connected {
                    let pending = form.pending.take().is_some();
                    form.clear_header_values(window, cx);
                    form.submitted = None;
                    form.conflict = None;
                    form.probing = None;
                    form.preview = None;
                    form.error = Some(if pending {
                        "error-outcome-unknown"
                    } else {
                        "error-engine-unavailable"
                    });
                } else {
                    form.sync_source(window, cx);
                }
                form.connected = connected;
                cx.notify();
            },
        ));
        Self {
            controller,
            url,
            directory: input(
                directory,
                strings.text("new-directory-placeholder"),
                window,
                cx,
            ),
            name: input(
                String::new(),
                strings.text("new-name-placeholder"),
                window,
                cx,
            ),
            connections,
            checksum,
            strings,
            category_id: None,
            source_revision: 0,
            source_value: String::new(),
            source_headers: Some(RequestHeaders::default()),
            source_options: None,
            request_notice: None,
            advanced: false,
            headers: Vec::new(),
            next_header_id: 0,
            checksum_algorithm: None,
            connected,
            probing: None,
            preview: None,
            start: true,
            pending: None,
            submitted: None,
            conflict: None,
            remember_numbering: false,
            error: None,
            _subscriptions: subscriptions,
        }
    }

    fn sync_source(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let source = self.url.read(cx).value().to_string();
        if !self.source_value.is_empty()
            && source != self.source_value
            && !request::same_origin(&source, &self.source_value)
        {
            let had_headers = !self.headers.is_empty();
            self.clear_header_values(window, cx);
            if had_headers {
                self.request_notice = Some("new-headers-cleared");
            }
        }
        let headers = self.request_headers(cx).ok();
        let options = self.task_options(cx).ok();
        if source == self.source_value
            && headers == self.source_headers
            && options == self.source_options
        {
            return;
        }
        self.source_value = source;
        self.source_headers = headers;
        self.source_options = options;
        self.source_revision = self.source_revision.wrapping_add(1);
        self.probing = None;
        self.preview = None;
        self.error = None;
        self.name.update(cx, |name, cx| {
            name.set_placeholder(self.strings.text("new-name-placeholder"), window, cx);
        });
        cx.notify();
    }

    fn probe(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_source(window, cx);
        if self.pending.is_some() || self.probing.is_some() {
            return;
        }
        let request = match self.probe_request(cx) {
            Ok(request) => request,
            Err(error) => {
                self.error = Some(error);
                cx.notify();
                return;
            }
        };
        self.error = None;
        self.preview = None;
        self.name.update(cx, |name, cx| {
            name.set_placeholder(self.strings.text("new-name-placeholder"), window, cx);
        });
        self.probing = self
            .controller
            .update(cx, |controller, cx| {
                controller.submit(Command::ProbeSource { request }, cx)
            })
            .map(|id| (id, self.source_revision));
        cx.notify();
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_source(window, cx);
        if self.pending.is_some() || self.conflict.is_some() {
            return;
        }
        let source = self.url.read(cx).value().trim().to_owned();
        let directory = self.directory.read(cx).value().trim().to_owned();
        let name = self.name.read(cx).value().trim().to_owned();
        let validation = if od_core::model::validate_source(&source).is_err() {
            Some("form-invalid-url")
        } else if directory.is_empty()
            || od_core::model::path_text(std::path::Path::new(&directory)).is_err()
        {
            Some("form-invalid-directory")
        } else {
            None
        };
        if let Some(error) = validation {
            self.error = Some(error);
            cx.notify();
            return;
        }
        let request = match self.probe_request(cx) {
            Ok(request) => request,
            Err(error) => {
                self.error = Some(error);
                cx.notify();
                return;
            }
        };
        let task = NewTask {
            interactive_name: true,
            category_id: self.category_id,
            source,
            save_dir: PathBuf::from(directory),
            file_name: (!name.is_empty()).then_some(name),
            options: request.options,
            headers: request.headers,
            start: self.start,
        };
        self.submitted = Some(task);
        self.choose_creation(
            self.controller.read(cx).settings.name_conflict.into(),
            false,
            cx,
        );
        self.clear_header_values(window, cx);
        if self.pending.is_none() {
            self.submitted = None;
        }
    }
}

impl NewForm {
    fn general_fields(&self, cx: &Context<Self>) -> AnyElement {
        let pending = self.pending.is_some();
        let mut categories = div().flex().flex_wrap().gap_1();
        for (id, label) in [
            (0, "new-category-auto"),
            (6, "category-other"),
            (1, "category-archives"),
            (4, "category-documents"),
            (3, "category-audio"),
            (5, "category-programs"),
            (2, "category-video"),
        ] {
            let category = (id != 0).then_some(id);
            categories = categories.child(
                Button::new(("new-category", id as usize))
                    .ghost()
                    .selected(self.category_id == category)
                    .disabled(pending)
                    .label(self.strings.text(label))
                    .on_click(cx.listener(move |form, _, _, cx| {
                        form.category_id = category;
                        cx.notify();
                    })),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap_4()
            .w_full()
            .child(editable_field(
                "new-url",
                "new-url",
                &self.url,
                &self.strings,
                pending,
            ))
            .child(
                Button::new("new-probe")
                    .label(self.strings.text(if self.probing.is_some() {
                        "new-probing"
                    } else {
                        "new-probe"
                    }))
                    .disabled(
                        pending || self.probing.is_some() || !self.controller.read(cx).connected,
                    )
                    .on_click(cx.listener(|form, _, window, cx| form.probe(window, cx))),
            )
            .when_some(self.preview.as_ref(), |view, preview| {
                let mut args = fluent_bundle::FluentArgs::new();
                args.set("name", preview.file_name.clone());
                args.set(
                    "size",
                    preview
                        .total_bytes
                        .map(|total| self.strings.bytes(total))
                        .unwrap_or_else(|| self.strings.text("size-unknown")),
                );
                args.set(
                    "resume",
                    self.strings.text(if preview.supports_resume {
                        "new-resume-yes"
                    } else {
                        "new-resume-no"
                    }),
                );
                view.child(
                    div()
                        .text_sm()
                        .child(self.strings.format("new-preview", Some(&args))),
                )
            })
            .child(editable_field(
                "new-directory",
                "new-directory",
                &self.directory,
                &self.strings,
                pending,
            ))
            .child(editable_field(
                "new-name",
                "new-name",
                &self.name,
                &self.strings,
                pending,
            ))
            .child(div().text_sm().child(self.strings.text("new-category")))
            .child(categories)
            .child(editable_field(
                "new-connections",
                "new-connections",
                &self.connections,
                &self.strings,
                pending,
            ))
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(self.strings.text("new-naming-note")),
            )
            .child(
                Button::new("start-immediately")
                    .ghost()
                    .selected(self.start)
                    .disabled(pending)
                    .label(self.strings.text(if self.start {
                        "new-start-now"
                    } else {
                        "new-start-later"
                    }))
                    .on_click(cx.listener(|form, _, _, cx| {
                        form.start = !form.start;
                        cx.notify();
                    })),
            )
            .into_any_element()
    }
}

impl Render for NewForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.conflict.is_some() {
            return self.conflict_view(cx);
        }
        let pending = self.pending.is_some();
        div()
            .flex()
            .flex_col()
            .gap_4()
            .w_full()
            .child(
                div().flex().gap_2().children(
                    [(false, "new-general-tab"), (true, "new-request-tab")]
                        .into_iter()
                        .enumerate()
                        .map(|(index, (advanced, key))| {
                            Button::new(("new-section", index))
                                .ghost()
                                .label(self.strings.text(key))
                                .selected(self.advanced == advanced)
                                .disabled(pending)
                                .on_click(cx.listener(move |form, _, _, cx| {
                                    form.advanced = advanced;
                                    cx.notify();
                                }))
                        }),
                ),
            )
            .child(
                div()
                    .id("new-fields")
                    .max_h(px(460.))
                    .overflow_y_scroll()
                    .child(if self.advanced {
                        self.request_fields(cx)
                    } else {
                        self.general_fields(cx)
                    }),
            )
            .when_some(self.request_notice, |view, key| {
                view.child(div().text_sm().child(self.strings.text(key)))
            })
            .when_some(self.error, |view, key| {
                view.child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().danger)
                        .child(self.strings.text(key)),
                )
            })
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("new-cancel")
                            .label(self.strings.text("action-cancel"))
                            .disabled(pending)
                            .on_click(cx.listener(|form, _, window, cx| form.close(window, cx))),
                    )
                    .child(
                        Button::new("new-submit")
                            .primary()
                            .label(self.strings.text(if pending {
                                "action-saving"
                            } else {
                                "action-add"
                            }))
                            .disabled(pending || !self.controller.read(cx).connected)
                            .on_click(cx.listener(|form, _, window, cx| form.submit(window, cx))),
                    ),
            )
            .into_any_element()
    }
}

mod settings;
pub(crate) use settings::open_settings;

#[cfg(test)]
mod tests;
