use od_core::creation::ResponseNamePrompt;
use od_core::model::TaskId;

use super::*;

pub(crate) fn maybe_open_response_name(
    controller: Entity<Controller>,
    window: &mut Window,
    cx: &mut App,
) {
    if !window.is_window_active() || !window.is_visible() || window.has_active_dialog(cx) {
        return;
    }
    let id = controller.read(cx).response_names.keys().next().copied();
    if let Some(id) = id {
        open_response_name(controller, id, window, cx);
    }
}

pub(crate) fn open_response_name(
    controller: Entity<Controller>,
    id: TaskId,
    window: &mut Window,
    cx: &mut App,
) {
    if window.has_active_dialog(cx) || !controller.read(cx).connected {
        return;
    }
    let Some(prompt) = controller.read(cx).response_names.get(&id).cloned() else {
        return;
    };
    let form = cx.new(|cx| ResponseForm::new(controller, prompt, window, cx));
    window.open_dialog(cx, move |dialog, _, cx| {
        let cancel = form.clone();
        let close = form.clone();
        let data = form.read(cx);
        let title = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .flex_1()
                    .child(data.strings.text("new-response-title")),
            )
            .child(
                Button::new("response-dialog-close")
                    .small()
                    .ghost()
                    .icon(IconName::Close)
                    .accessibility_label(data.strings.text("action-cancel"))
                    .disabled(data.pending.is_some())
                    .on_click(move |_, window, cx| {
                        close.update(cx, |form, cx| form.cancel(window, cx))
                    }),
            );
        dialog
            .title(title)
            .w(px(570.))
            .overlay_closable(false)
            .close_button(false)
            .on_ok(|_, _, _| false)
            .on_cancel(move |_, window, cx| {
                cancel.update(cx, |form, cx| form.cancel(window, cx));
                false
            })
            .child(form.clone())
    });
}

struct ResponseForm {
    controller: Entity<Controller>,
    prompt: ResponseNamePrompt,
    strings: Rc<Localizer>,
    pending: Option<(u64, [u8; 16])>,
    remember_numbering: bool,
    error: Option<&'static str>,
    _subscriptions: Vec<Subscription>,
}

impl ResponseForm {
    fn new(
        controller: Entity<Controller>,
        prompt: ResponseNamePrompt,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let strings = controller.read(cx).strings.clone();
        let replies = cx.subscribe_in(
            &controller,
            window,
            |form: &mut Self, _, reply: &Reply, window, cx| {
                let Some((id, nonce)) = form.pending else {
                    return;
                };
                if reply.id != id {
                    return;
                }
                form.pending = None;
                // A reply to a previous prompt must never dismiss its successor.
                if nonce != form.prompt.nonce
                    || form
                        .controller
                        .read(cx)
                        .response_names
                        .get(&form.prompt.id)
                        .is_some_and(|prompt| prompt.nonce != nonce)
                {
                    cx.notify();
                    return;
                }
                match &reply.result {
                    Ok(Response::ResponseNamePending { .. }) => {
                        form.error = Some("new-response-changed")
                    }
                    Ok(Response::Task { .. } | Response::Ack) => window.close_dialog(cx),
                    Err(od_core::protocol::CommandError::Conflict) => {
                        form.error = Some("new-response-changed")
                    }
                    Err(error) => form.error = Some(command_error_key(*error)),
                    _ => form.error = Some("error-invalid-request"),
                }
                cx.notify();
            },
        );
        let observed = cx.observe_in(
            &controller,
            window,
            |form: &mut Self, controller, window, cx| {
                let current = controller.read(cx);
                form.strings = current.strings.clone();
                if !current.connected {
                    window.close_dialog(cx);
                    return;
                }
                let Some(prompt) = current.response_names.get(&form.prompt.id) else {
                    window.close_dialog(cx);
                    return;
                };
                if prompt.nonce != form.prompt.nonce {
                    form.prompt = prompt.clone();
                    form.remember_numbering = false;
                    form.error = None;
                    cx.notify();
                }
            },
        );
        Self {
            controller,
            prompt,
            strings,
            pending: None,
            remember_numbering: false,
            error: None,
            _subscriptions: vec![replies, observed],
        }
    }

    fn choose(&mut self, choice: CreationChoice, remember: bool, cx: &mut Context<Self>) {
        self.submit(Some(choice), remember, cx);
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.controller.read(cx).connected {
            window.close_dialog(cx);
            return;
        }
        self.submit(None, false, cx);
    }

    fn submit(&mut self, choice: Option<CreationChoice>, remember: bool, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        let current = self.controller.read(cx);
        if !current.connected
            || current
                .response_names
                .get(&self.prompt.id)
                .is_none_or(|prompt| prompt.nonce != self.prompt.nonce)
        {
            self.error = Some("new-response-changed");
            cx.notify();
            return;
        }
        self.error = None;
        let nonce = self.prompt.nonce;
        self.pending = self
            .controller
            .update(cx, |controller, cx| {
                controller.submit(
                    Command::ChooseResponseName {
                        id: self.prompt.id,
                        nonce,
                        choice,
                        remember_numbering: remember,
                    },
                    cx,
                )
            })
            .map(|id| (id, nonce));
        cx.notify();
    }
}

impl Render for ResponseForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pending = self.pending.is_some() || !self.controller.read(cx).connected;
        div()
            .flex()
            .flex_col()
            .gap_4()
            .w_full()
            .child(
                div()
                    .text_sm()
                    .child(self.strings.text("new-response-note")),
            )
            .child(conflict::description(&self.prompt.conflict, &self.strings))
            .child(
                Button::new("response-remember")
                    .ghost()
                    .selected(self.remember_numbering)
                    .disabled(pending)
                    .label(self.strings.text("new-conflict-remember"))
                    .on_click(cx.listener(|form, _, _, cx| {
                        form.remember_numbering = !form.remember_numbering;
                        cx.notify();
                    })),
            )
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
                    .flex_wrap()
                    .gap_2()
                    .child(
                        Button::new("response-cancel")
                            .label(self.strings.text("action-cancel"))
                            .disabled(self.pending.is_some())
                            .on_click(cx.listener(|form, _, window, cx| form.cancel(window, cx))),
                    )
                    .child(conflict::choice_buttons(
                        &self.prompt.conflict,
                        &self.strings,
                        pending,
                        self.remember_numbering,
                        Self::choose,
                        cx,
                    )),
            )
    }
}

#[cfg(test)]
mod tests;
