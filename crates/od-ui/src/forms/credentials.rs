//! Account metadata stays in the view; password writes use the service port.

use od_core::proxy::{ProxyLoginInput, normalize_endpoint};
use od_core::secrets::{LoginVersion, SecretText, SiteLoginInput, normalize_prefix};

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Site,
    Proxy,
}

#[derive(Clone)]
struct Account {
    version: LoginVersion,
    address: String,
    username: String,
}

#[derive(Clone, Copy)]
enum Operation {
    Load,
    Save,
    Remove,
}

struct Editor {
    expected: Option<LoginVersion>,
}

pub(super) struct CredentialsView {
    controller: Entity<Controller>,
    strings: Rc<Localizer>,
    kind: Kind,
    accounts: Vec<Account>,
    loaded: bool,
    connected: bool,
    editor: Option<Editor>,
    removing: Option<Account>,
    address: Entity<InputState>,
    username: Entity<InputState>,
    password: Entity<InputState>,
    empty_password: bool,
    pending: Option<(u64, Operation)>,
    cleanup_pending: usize,
    error: Option<&'static str>,
    notice: Option<&'static str>,
    _subscriptions: Vec<Subscription>,
}

impl CredentialsView {
    pub(super) fn new(
        controller: Entity<Controller>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let strings = controller.read(cx).strings.clone();
        let connected = controller.read(cx).connected;
        let replies = cx.subscribe_in(
            &controller,
            window,
            |view: &mut Self, _, reply: &Reply, window, cx| {
                let Some((id, operation)) = view.pending else {
                    return;
                };
                if id != reply.id {
                    return;
                }
                view.pending = None;
                match (&reply.result, operation, view.kind) {
                    (
                        Ok(Response::SiteLogins {
                            logins,
                            pending_cleanup,
                        }),
                        Operation::Load,
                        Kind::Site,
                    ) => {
                        view.accounts = logins
                            .iter()
                            .map(|login| Account {
                                version: login.version(),
                                address: login.url_prefix.clone(),
                                username: login.username.clone(),
                            })
                            .collect();
                        view.loaded = true;
                        view.cleanup_pending = *pending_cleanup;
                    }
                    (
                        Ok(Response::ProxyLogins {
                            logins,
                            pending_cleanup,
                        }),
                        Operation::Load,
                        Kind::Proxy,
                    ) => {
                        view.accounts = logins
                            .iter()
                            .map(|login| Account {
                                version: login.version(),
                                address: login.endpoint.clone(),
                                username: login.username.clone(),
                            })
                            .collect();
                        view.loaded = true;
                        view.cleanup_pending = *pending_cleanup;
                    }
                    (Ok(Response::SiteLogin { .. }), Operation::Save, Kind::Site)
                    | (Ok(Response::ProxyLogin { .. }), Operation::Save, Kind::Proxy)
                    | (Ok(Response::Ack), Operation::Remove, _) => {
                        view.clear_password(window, cx);
                        view.editor = None;
                        view.removing = None;
                        view.notice = Some("credentials-saved");
                        view.load(cx);
                    }
                    (
                        Err(
                            od_core::protocol::CommandError::Conflict
                            | od_core::protocol::CommandError::NotFound,
                        ),
                        _,
                        _,
                    ) => {
                        view.error = Some("credentials-changed");
                    }
                    (
                        Err(od_core::protocol::CommandError::Unavailable),
                        Operation::Save | Operation::Remove,
                        _,
                    ) => {
                        view.error = Some("credentials-outcome-unknown");
                    }
                    (Err(error), _, _) => view.error = Some(command_error_key(*error)),
                    _ => view.error = Some("error-invalid-request"),
                }
                if matches!((&reply.result, operation), (Err(_), Operation::Remove)) {
                    // A failed keychain cleanup can follow a committed account removal.
                    view.removing = None;
                    view.load(cx);
                }
                cx.notify();
            },
        );
        let observed = cx.observe_in(
            &controller,
            window,
            |view: &mut Self, controller, window, cx| {
                let current = controller.read(cx);
                view.strings = current.strings.clone();
                if current.connected != view.connected {
                    view.connected = current.connected;
                    view.clear_password(window, cx);
                    if view.connected {
                        view.load(cx);
                    } else {
                        let uncertain = view
                            .pending
                            .is_some_and(|(_, operation)| !matches!(operation, Operation::Load));
                        view.pending = None;
                        view.loaded = false;
                        view.removing = None;
                        view.error = Some(if uncertain {
                            "credentials-outcome-unknown"
                        } else {
                            "error-engine-unavailable"
                        });
                    }
                }
                cx.notify();
            },
        );
        let mut view = Self {
            address: input(String::new(), String::new(), window, cx),
            username: input(String::new(), String::new(), window, cx),
            password: cx.new(|cx| InputState::new(window, cx).masked(true)),
            controller,
            strings,
            kind: Kind::Site,
            accounts: Vec::new(),
            loaded: false,
            connected,
            editor: None,
            removing: None,
            empty_password: false,
            pending: None,
            cleanup_pending: 0,
            error: None,
            notice: None,
            _subscriptions: vec![replies, observed],
        };
        view.load(cx);
        view
    }

    pub(super) fn busy(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn clear_password(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // set_value clears the component's undo history as well as visible text.
        self.password
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.empty_password = false;
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        if self.busy() || !self.connected {
            return;
        }
        self.loaded = false;
        let command = match self.kind {
            Kind::Site => Command::ListSiteLogins,
            Kind::Proxy => Command::ListProxyLogins,
        };
        self.pending = self
            .controller
            .update(cx, |controller, cx| controller.submit(command, cx))
            .map(|id| (id, Operation::Load));
        cx.notify();
    }

    fn switch(&mut self, kind: Kind, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy() || self.kind == kind {
            return;
        }
        self.clear_password(window, cx);
        self.kind = kind;
        self.editor = None;
        self.removing = None;
        self.accounts.clear();
        self.error = None;
        self.notice = None;
        self.load(cx);
    }

    fn edit(&mut self, account: Option<Account>, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy() || !self.connected || !self.loaded {
            return;
        }
        if account
            .as_ref()
            .is_some_and(|account| account.version.revision == 0)
        {
            self.error = Some("error-version");
            cx.notify();
            return;
        }
        self.clear_password(window, cx);
        self.address.update(cx, |input, cx| {
            input.set_value(
                account
                    .as_ref()
                    .map(|value| value.address.as_str())
                    .unwrap_or_default(),
                window,
                cx,
            )
        });
        self.username.update(cx, |input, cx| {
            input.set_value(
                account
                    .as_ref()
                    .map(|value| value.username.as_str())
                    .unwrap_or_default(),
                window,
                cx,
            )
        });
        self.editor = Some(Editor {
            expected: account.as_ref().map(|value| value.version),
        });
        self.removing = None;
        self.error = None;
        self.notice = None;
        if account.is_some() {
            self.password.read(cx).focus_handle(cx).focus(window, cx);
        } else {
            self.address.read(cx).focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }

    fn back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        self.clear_password(window, cx);
        self.editor = None;
        self.removing = None;
        self.error = None;
        self.notice = None;
        self.load(cx);
        cx.notify();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy() || !self.connected {
            return;
        }
        let Some(editor) = &self.editor else {
            return;
        };
        let expected = editor.expected;
        let secret = self.password.read(cx).value().to_string();
        if secret.is_empty() && !self.empty_password {
            self.error = Some("credentials-password-required");
            cx.notify();
            return;
        }
        let address = self.address.read(cx).value().trim().to_owned();
        let username = self.username.read(cx).value().to_string();
        let password = SecretText::new(secret);
        let command = match self.kind {
            Kind::Site => {
                let login = SiteLoginInput {
                    url_prefix: address,
                    username,
                    password,
                };
                login
                    .validate()
                    .ok()
                    .and_then(|()| normalize_prefix(&login.url_prefix).ok())
                    .map(|prefix| Command::PutSiteLoginIfUnchanged {
                        login: SiteLoginInput {
                            url_prefix: prefix,
                            ..login
                        },
                        expected,
                    })
            }
            Kind::Proxy => {
                let login = ProxyLoginInput {
                    endpoint: address,
                    username,
                    password,
                };
                login
                    .validate()
                    .ok()
                    .and_then(|()| normalize_endpoint(&login.endpoint).ok())
                    .map(|endpoint| Command::PutProxyLoginIfUnchanged {
                        login: ProxyLoginInput { endpoint, ..login },
                        expected,
                    })
            }
        };
        let Some(command) = command else {
            self.error = Some("credentials-invalid");
            cx.notify();
            return;
        };
        self.error = None;
        self.notice = None;
        self.pending = self
            .controller
            .update(cx, |controller, cx| controller.submit(command, cx))
            .map(|id| (id, Operation::Save));
        self.clear_password(window, cx);
        cx.notify();
    }

    fn ask_remove(&mut self, account: Account, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy() || !self.connected || !self.loaded {
            return;
        }
        if account.version.revision == 0 {
            self.error = Some("error-version");
            cx.notify();
            return;
        }
        self.clear_password(window, cx);
        self.editor = None;
        self.removing = Some(account);
        self.error = None;
        self.notice = None;
        cx.notify();
    }

    fn remove(&mut self, cx: &mut Context<Self>) {
        if self.busy() || !self.connected {
            return;
        }
        let Some(account) = &self.removing else {
            return;
        };
        let expected = account.version;
        let command = match self.kind {
            Kind::Site => Command::RemoveSiteLoginIfUnchanged { expected },
            Kind::Proxy => Command::RemoveProxyLoginIfUnchanged { expected },
        };
        self.error = None;
        self.pending = self
            .controller
            .update(cx, |controller, cx| controller.submit(command, cx))
            .map(|id| (id, Operation::Remove));
        cx.notify();
    }

    fn list(&self, cx: &Context<Self>) -> AnyElement {
        let disabled = self.busy() || !self.connected || !self.loaded;
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        Button::new("credentials-new")
                            .primary()
                            .label(self.strings.text("credentials-add"))
                            .disabled(disabled)
                            .on_click(
                                cx.listener(|view, _, window, cx| view.edit(None, window, cx)),
                            ),
                    )
                    .child(
                        Button::new("credentials-refresh")
                            .label(self.strings.text("credentials-refresh"))
                            .disabled(self.busy() || !self.connected)
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.error = None;
                                view.notice = None;
                                view.load(cx);
                            })),
                    ),
            )
            .when(self.loaded && self.accounts.is_empty(), |view| {
                view.child(
                    div()
                        .text_sm()
                        .child(self.strings.text("credentials-empty")),
                )
            })
            .children(self.accounts.iter().map(|account| {
                let edit = account.clone();
                let remove = account.clone();
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded_md()
                    .child(
                        div()
                            .text_sm()
                            .whitespace_normal()
                            .child(account.address.clone()),
                    )
                    .child(
                        div()
                            .text_sm()
                            .whitespace_normal()
                            .child(account.username.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                Button::new(("credentials-edit", account.version.id as u64))
                                    .small()
                                    .label(self.strings.text("credentials-replace"))
                                    .disabled(disabled)
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        view.edit(Some(edit.clone()), window, cx)
                                    })),
                            )
                            .child(
                                Button::new(("credentials-delete", account.version.id as u64))
                                    .small()
                                    .label(self.strings.text("credentials-delete"))
                                    .disabled(disabled)
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        view.ask_remove(remove.clone(), window, cx)
                                    })),
                            ),
                    )
            }))
            .into_any_element()
    }

    fn editor(&self, cx: &Context<Self>) -> AnyElement {
        let disabled = self.busy() || !self.connected;
        let existing = self
            .editor
            .as_ref()
            .is_some_and(|editor| editor.expected.is_some());
        let address_key = match self.kind {
            Kind::Site => "credentials-site-address",
            Kind::Proxy => "credentials-proxy-address",
        };
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(div().text_sm().child(self.strings.text(if existing {
                "credentials-replace-note"
            } else {
                "credentials-new-note"
            })))
            .child(editable_field(
                "credentials-address",
                address_key,
                &self.address,
                &self.strings,
                disabled || existing,
            ))
            .child(editable_field(
                "credentials-username",
                "credentials-username",
                &self.username,
                &self.strings,
                disabled,
            ))
            .child(editable_field(
                "credentials-password",
                "credentials-password",
                &self.password,
                &self.strings,
                disabled || self.empty_password,
            ))
            .child(
                Button::new("credentials-empty-password")
                    .ghost()
                    .selected(self.empty_password)
                    .label(self.strings.text("credentials-empty-password"))
                    .disabled(disabled)
                    .on_click(cx.listener(|view, _, window, cx| {
                        let enabled = !view.empty_password;
                        view.clear_password(window, cx);
                        view.empty_password = enabled;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        Button::new("credentials-back")
                            .label(self.strings.text("credentials-back"))
                            .disabled(self.busy())
                            .on_click(cx.listener(|view, _, window, cx| view.back(window, cx))),
                    )
                    .child(
                        Button::new("credentials-save")
                            .primary()
                            .label(self.strings.text(if self.busy() {
                                "action-saving"
                            } else {
                                "action-save"
                            }))
                            .disabled(disabled)
                            .on_click(cx.listener(|view, _, window, cx| view.save(window, cx))),
                    ),
            )
            .into_any_element()
    }
}

impl Render for CredentialsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tabs = div().flex().gap_2().flex_wrap().children(
            [
                (Kind::Site, "credentials-sites"),
                (Kind::Proxy, "credentials-proxies"),
            ]
            .into_iter()
            .enumerate()
            .map(|(index, (kind, label))| {
                Button::new(("credentials-kind", index))
                    .ghost()
                    .selected(self.kind == kind)
                    .label(self.strings.text(label))
                    .disabled(self.busy())
                    .on_click(cx.listener(move |view, _, window, cx| view.switch(kind, window, cx)))
            }),
        );
        let content = if self.editor.is_some() {
            self.editor(cx)
        } else if let Some(account) = &self.removing {
            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .text_sm()
                        .child(self.strings.text("credentials-delete-confirm")),
                )
                .child(
                    div()
                        .text_sm()
                        .whitespace_normal()
                        .child(account.address.clone()),
                )
                .child(
                    div()
                        .text_sm()
                        .whitespace_normal()
                        .child(account.username.clone()),
                )
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .flex_wrap()
                        .child(
                            Button::new("credentials-keep")
                                .label(self.strings.text("action-cancel"))
                                .disabled(self.busy())
                                .on_click(cx.listener(|view, _, window, cx| view.back(window, cx))),
                        )
                        .child(
                            Button::new("credentials-confirm-delete")
                                .label(self.strings.text("credentials-confirm-delete"))
                                .disabled(self.busy() || !self.connected)
                                .on_click(cx.listener(|view, _, _, cx| view.remove(cx))),
                        ),
                )
                .into_any_element()
        } else {
            self.list(cx)
        };
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(tabs)
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(self.strings.text("credentials-storage-note")),
            )
            .child(content)
            .when_some(self.error, |view, key| {
                view.child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().danger)
                        .child(self.strings.text(key)),
                )
            })
            .when_some(self.notice, |view, key| {
                view.child(div().text_sm().child(self.strings.text(key)))
            })
            .when(self.cleanup_pending > 0, |view| {
                view.child(
                    div()
                        .text_sm()
                        .child(self.strings.text("credentials-cleanup-pending")),
                )
            })
    }
}

#[cfg(test)]
mod tests;
