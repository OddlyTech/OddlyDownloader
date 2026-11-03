//! Request fields are validated locally and sent only through the command port.

use std::collections::BTreeMap;

use od_core::checksum::Checksum;
use od_core::secrets::SecretText;

use super::*;

pub(super) struct HeaderField {
    id: usize,
    name: Entity<InputState>,
    value: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

pub(super) fn same_origin(left: &str, right: &str) -> bool {
    match (
        od_core::model::validate_source(left.trim()),
        od_core::model::validate_source(right.trim()),
    ) {
        (Ok(left), Ok(right)) => {
            left.scheme() == right.scheme()
                && left.host_str() == right.host_str()
                && left.port_or_known_default() == right.port_or_known_default()
        }
        _ => false,
    }
}

impl NewForm {
    fn add_header(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_some() || self.headers.len() >= 64 {
            return;
        }
        // Bind new input to the source visible when editing begins.
        self.sync_source(window, cx);
        self.request_notice = None;
        let name = input(
            String::new(),
            self.strings.text("new-header-name"),
            window,
            cx,
        );
        let value = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(self.strings.text("new-header-value"))
        });
        let mut subscriptions = Vec::new();
        for field in [&name, &value] {
            subscriptions.push(
                cx.observe_in(field, window, |form: &mut Self, _, window, cx| {
                    form.sync_source(window, cx);
                }),
            );
        }
        let id = self.next_header_id;
        self.next_header_id = self.next_header_id.wrapping_add(1);
        name.read(cx).focus_handle(cx).focus(window, cx);
        self.headers.push(HeaderField {
            id,
            name,
            value,
            _subscriptions: subscriptions,
        });
        cx.notify();
    }

    fn remove_header(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        if let Some(index) = self.headers.iter().position(|row| row.id == id) {
            let row = self.headers.remove(index);
            row.value
                .update(cx, |input, cx| input.set_value("", window, cx));
            row.name
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.sync_source(window, cx);
            cx.notify();
        }
    }

    pub(super) fn clear_header_values(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for row in self.headers.drain(..) {
            // set_value also discards undo history, including pasted secret text.
            row.value
                .update(cx, |input, cx| input.set_value("", window, cx));
            row.name
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.source_headers = Some(RequestHeaders::default());
        self.probing = None;
        self.preview = None;
    }

    pub(super) fn prepare_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.pending.is_some() {
            return false;
        }
        self.clear_header_values(window, cx);
        self.submitted = None;
        self.probing = None;
        self.preview = None;
        true
    }

    pub(super) fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.prepare_close(window, cx) {
            window.close_dialog(cx);
        }
    }

    pub(super) fn request_headers(&self, cx: &App) -> Result<RequestHeaders, &'static str> {
        let mut headers = BTreeMap::new();
        for row in &self.headers {
            let name = row.name.read(cx).value();
            let value = row.value.read(cx).value();
            if name.is_empty() && value.is_empty() {
                continue;
            }
            let name = name.trim().to_ascii_lowercase();
            if headers
                .insert(name, SecretText::new(value.to_string()))
                .is_some()
            {
                return Err("new-headers-invalid");
            }
        }
        let headers = RequestHeaders(headers);
        headers.validate().map_err(|_| "new-headers-invalid")?;
        Ok(headers)
    }

    pub(super) fn task_options(&self, cx: &App) -> Result<TaskOptions, &'static str> {
        let connections = self
            .connections
            .read(cx)
            .value()
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|value| *value <= 32)
            .ok_or("form-invalid-connections")?;
        let checksum = self
            .checksum_algorithm
            .map(|algorithm| {
                let checksum = Checksum {
                    algorithm,
                    value: self.checksum.read(cx).value().trim().to_ascii_lowercase(),
                };
                checksum.validate().map_err(|_| "new-checksum-invalid")?;
                Ok::<Checksum, &'static str>(checksum)
            })
            .transpose()?;
        let settings = &self.controller.read(cx).settings;
        Ok(TaskOptions {
            connections: (connections != 0).then_some(connections),
            max_retries: settings.max_retries,
            no_proxy: false,
            proxy: settings.proxy.clone(),
            allocation: settings.allocation,
            checksum,
        })
    }

    pub(super) fn probe_request(&self, cx: &App) -> Result<ProbeRequest, &'static str> {
        let source = self.url.read(cx).value().trim().to_owned();
        let parsed = od_core::model::validate_source(&source).map_err(|_| "form-invalid-url")?;
        let headers = self.request_headers(cx)?;
        if !headers.is_empty() && !matches!(parsed.scheme(), "http" | "https") {
            return Err("new-headers-http-only");
        }
        Ok(ProbeRequest {
            source,
            headers,
            options: Some(self.task_options(cx)?),
        })
    }

    pub(super) fn request_fields(&self, cx: &Context<Self>) -> AnyElement {
        let pending = self.pending.is_some();
        let checksum_choices = [
            (None, "new-checksum-none"),
            (Some(HashAlgorithm::Sha256), "new-checksum-sha256"),
            (Some(HashAlgorithm::Sha1), "new-checksum-sha1"),
            (Some(HashAlgorithm::Md5), "new-checksum-md5"),
        ];
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(div().text_sm().child(self.strings.text("new-checksum")))
            .child(
                div().flex().flex_wrap().gap_1().children(
                    checksum_choices
                        .into_iter()
                        .enumerate()
                        .map(|(index, (algorithm, key))| {
                            Button::new(("new-checksum-kind", index))
                                .ghost()
                                .label(self.strings.text(key))
                                .selected(self.checksum_algorithm == algorithm)
                                .disabled(pending)
                                .on_click(cx.listener(move |form, _, window, cx| {
                                    form.checksum_algorithm = algorithm;
                                    form.sync_source(window, cx);
                                    cx.notify();
                                }))
                        }),
                ),
            )
            .when(self.checksum_algorithm.is_some(), |view| {
                view.child(editable_field(
                    "new-checksum-value",
                    "new-checksum-value",
                    &self.checksum,
                    &self.strings,
                    pending,
                ))
            })
            .child(div().text_sm().child(self.strings.text("new-headers")))
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(self.strings.text("new-headers-note")),
            )
            .children(self.headers.iter().map(|row| {
                let id = row.id;
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_2()
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded_md()
                    .child(
                        Input::new(&row.name)
                            .id(("header-name", id))
                            .aria_label(self.strings.text("new-header-name"))
                            .disabled(pending),
                    )
                    .child(
                        Input::new(&row.value)
                            .id(("header-value", id))
                            .aria_label(self.strings.text("new-header-value"))
                            .disabled(pending),
                    )
                    .child(
                        Button::new(("header-remove", id))
                            .small()
                            .label(self.strings.text("new-header-remove"))
                            .disabled(pending)
                            .on_click(cx.listener(move |form, _, window, cx| {
                                form.remove_header(id, window, cx)
                            })),
                    )
            }))
            .child(
                Button::new("new-header-add")
                    .label(self.strings.text("new-header-add"))
                    .disabled(pending || self.headers.len() >= 64)
                    .on_click(cx.listener(|form, _, window, cx| form.add_header(window, cx))),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests;
