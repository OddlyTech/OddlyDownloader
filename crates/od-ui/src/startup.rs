//! Startup controls use their own bounded platform port and never write settings files.

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit::{
    AnyElement, App, Context, Entity, IntoElement as _, ParentElement as _, Styled as _, div,
    prelude::*,
};
use od_core::startup::{
    StartupCommand, StartupError, StartupFrontend, StartupReply, StartupRequest, StartupState,
};

use crate::localization::Localizer;

pub(crate) struct StartupControl {
    requests: Option<async_channel::Sender<StartupRequest>>,
    pub state: Option<StartupState>,
    error: Option<&'static str>,
    pending: Option<u64>,
    next: u64,
}

impl StartupControl {
    pub fn new(frontend: Option<StartupFrontend>, cx: &mut Context<Self>) -> Self {
        let requests = frontend.map(|frontend| {
            cx.spawn(async move |view, cx| {
                while let Ok(reply) = frontend.replies.recv().await {
                    if view.update(cx, |view, cx| view.reply(reply, cx)).is_err() {
                        return;
                    }
                }
                let _ = view.update(cx, |view, cx| {
                    view.requests = None;
                    view.pending = None;
                    view.state = None;
                    view.error = Some("startup-unavailable");
                    cx.notify();
                });
            })
            .detach();
            frontend.requests
        });
        Self {
            error: requests.is_none().then_some("startup-unavailable"),
            requests,
            state: None,
            pending: None,
            next: 1,
        }
    }

    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }

    pub fn read(&mut self, cx: &mut Context<Self>) {
        self.submit(StartupCommand::Read, cx);
    }

    fn set(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let Some(expected @ (StartupState::Enabled | StartupState::Disabled)) = self.state else {
            return;
        };
        self.submit(StartupCommand::Set { expected, enabled }, cx);
    }

    fn submit(&mut self, command: StartupCommand, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        let id = self.next;
        self.next = self.next.wrapping_add(1).max(1);
        if self
            .requests
            .as_ref()
            .is_some_and(|requests| requests.try_send(StartupRequest { id, command }).is_ok())
        {
            self.pending = Some(id);
            self.error = None;
        } else {
            self.state = None;
            self.error = Some("startup-unavailable");
        }
        cx.notify();
    }

    fn reply(&mut self, reply: StartupReply, cx: &mut Context<Self>) {
        if self.pending != Some(reply.id) {
            return;
        }
        self.pending = None;
        match reply.result {
            Ok(state) => {
                self.state = Some(state);
                self.error = None;
            }
            Err(error) => {
                self.state = None;
                self.error = Some(match error {
                    StartupError::Unavailable => "startup-unavailable",
                    StartupError::Conflict => "startup-changed",
                    StartupError::Storage => "startup-error",
                });
            }
        }
        cx.notify();
    }
}

pub(crate) fn controls(
    control: Entity<StartupControl>,
    strings: &Localizer,
    disabled: bool,
    cx: &App,
) -> AnyElement {
    let data = control.read(cx);
    let pending = disabled || data.busy();
    let state = data.state;
    let error = data.error;
    let refresh = control.clone();
    let status = if data.busy() {
        "startup-loading"
    } else {
        match state {
            Some(StartupState::Enabled) => "startup-enabled",
            Some(StartupState::Disabled) => "startup-disabled",
            Some(StartupState::Occupied) => "startup-occupied",
            None => "startup-unavailable",
        }
    };
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(div().text_sm().child(strings.text("startup-title")))
        .child(
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(strings.text(status)),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_2()
                .child(
                    Button::new("startup-refresh")
                        .ghost()
                        .label(strings.text("startup-refresh"))
                        .disabled(pending || data.requests.is_none())
                        .on_click(move |_, _, cx| {
                            refresh.update(cx, |control, cx| control.read(cx))
                        }),
                )
                .when(
                    matches!(state, Some(StartupState::Enabled | StartupState::Disabled)),
                    |row| {
                        let enabled = state == Some(StartupState::Enabled);
                        row.child(
                            Button::new("startup-toggle")
                                .ghost()
                                .label(strings.text(if enabled {
                                    "startup-disable"
                                } else {
                                    "startup-enable"
                                }))
                                .disabled(pending)
                                .on_click(move |_, _, cx| {
                                    control.update(cx, |control, cx| control.set(!enabled, cx))
                                }),
                        )
                    },
                ),
        )
        .child(
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(strings.text("startup-note")),
        )
        .when_some(error.filter(|key| *key != status), |view, key| {
            view.child(
                div()
                    .text_sm()
                    .text_color(cx.theme().danger)
                    .child(strings.text(key)),
            )
        })
        .into_any_element()
}

#[cfg(test)]
mod tests;
