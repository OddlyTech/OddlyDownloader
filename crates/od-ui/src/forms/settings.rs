//! Keep local edits separate from live settings until a conditional save succeeds.

use od_core::model::Allocation;
use od_core::protocol::CommandError;
use od_core::proxy::ProxyConfig;
use od_core::settings::{Settings, Theme};

use super::*;

pub(crate) fn open_settings(controller: Entity<Controller>, window: &mut Window, cx: &mut App) {
    if window.has_active_dialog(cx) {
        return;
    }
    let form = cx.new(|cx| SettingsForm::new(controller, window, cx));
    window.open_dialog(cx, move |dialog, _, cx| {
        let confirm = form.clone();
        let cancel = form.clone();
        let close = form.clone();
        let strings = form.read(cx).strings.clone();
        let busy = form.read(cx).busy(cx);
        dialog
            .title(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(div().flex_1().child(strings.text("settings-title")))
                    .child(
                        Button::new("settings-close")
                            .small()
                            .ghost()
                            .icon(IconName::Close)
                            .accessibility_label(strings.text("action-close"))
                            .disabled(busy)
                            .on_click(move |_, window, cx| {
                                if close.update(cx, |form, cx| form.prepare_close(window, cx)) {
                                    window.close_dialog(cx);
                                }
                            }),
                    ),
            )
            .w(px(740.))
            .overlay_closable(false)
            .close_button(false)
            .on_ok(move |_, _, cx| {
                confirm.update(cx, |form, cx| form.submit(cx));
                false
            })
            .on_cancel(move |_, window, cx| {
                cancel.update(cx, |form, cx| form.prepare_close(window, cx))
            })
            .child(form.clone())
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    General,
    Downloads,
    Connections,
    Appearance,
    Accounts,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProxyMode {
    System,
    Direct,
    Manual,
}

fn proxy_editor(proxy: &ProxyConfig) -> (ProxyMode, String) {
    match proxy {
        ProxyConfig::System => (ProxyMode::System, String::new()),
        ProxyConfig::Direct => (ProxyMode::Direct, String::new()),
        ProxyConfig::Manual { url } => (ProxyMode::Manual, url.clone()),
    }
}

struct SettingsForm {
    controller: Entity<Controller>,
    strings: Rc<Localizer>,
    baseline: Settings,
    settings: Settings,
    section: Section,
    proxy_mode: ProxyMode,
    directory: Entity<InputState>,
    parallel: Entity<InputState>,
    connections: Entity<InputState>,
    retries: Entity<InputState>,
    proxy: Entity<InputState>,
    credentials: Option<Entity<credentials::CredentialsView>>,
    startup: Entity<crate::startup::StartupControl>,
    pending: Option<u64>,
    error: Option<&'static str>,
    _subscription: Subscription,
    _startup_subscription: Subscription,
}

impl SettingsForm {
    fn new(controller: Entity<Controller>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let current = controller.read(cx);
        let strings = current.strings.clone();
        let settings = current.settings.clone();
        let startup = current.startup.clone();
        let startup_subscription = cx.observe(&startup, |_, _, cx| cx.notify());
        startup.update(cx, |startup, cx| startup.read(cx));
        let subscription = cx.subscribe_in(
            &controller,
            window,
            |form: &mut Self, _, reply: &Reply, window, cx| {
                if form.pending == Some(reply.id) {
                    form.pending = None;
                    match &reply.result {
                        Ok(Response::Settings { .. }) => window.close_dialog(cx),
                        Err(CommandError::Conflict) => {
                            form.error = Some("form-settings-changed");
                        }
                        Err(error) => form.error = Some(command_error_key(*error)),
                        _ => form.error = Some("error-invalid-request"),
                    }
                    cx.notify();
                }
            },
        );
        let (proxy_mode, proxy) = proxy_editor(&settings.proxy);
        Self {
            controller,
            directory: input(
                settings
                    .download_dir
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                strings.text("settings-directory-placeholder"),
                window,
                cx,
            ),
            parallel: input(settings.max_parallel.to_string(), String::new(), window, cx),
            connections: input(
                settings.connections.unwrap_or(0).to_string(),
                String::new(),
                window,
                cx,
            ),
            retries: input(settings.max_retries.to_string(), String::new(), window, cx),
            proxy: input(
                proxy,
                strings.text("settings-proxy-placeholder"),
                window,
                cx,
            ),
            strings,
            credentials: None,
            startup,
            baseline: settings.clone(),
            settings,
            section: Section::General,
            proxy_mode,
            pending: None,
            error: None,
            _subscription: subscription,
            _startup_subscription: startup_subscription,
        }
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        let current = self.controller.read(cx);
        let settings = current.settings.clone();
        self.strings = current.strings.clone();
        let (mode, proxy) = proxy_editor(&settings.proxy);
        for (input, value) in [
            (
                &self.directory,
                settings
                    .download_dir
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ),
            (&self.parallel, settings.max_parallel.to_string()),
            (
                &self.connections,
                settings.connections.unwrap_or(0).to_string(),
            ),
            (&self.retries, settings.max_retries.to_string()),
            (&self.proxy, proxy),
        ] {
            input.update(cx, |input, cx| input.set_value(value, window, cx));
        }
        self.proxy_mode = mode;
        self.baseline = settings.clone();
        self.settings = settings;
        self.error = None;
        cx.notify();
    }

    fn edited(&self, cx: &App) -> Option<Settings> {
        let mut settings = self.settings.clone();
        let parallel = self
            .parallel
            .read(cx)
            .value()
            .trim()
            .parse::<usize>()
            .ok()?;
        let connections = self
            .connections
            .read(cx)
            .value()
            .trim()
            .parse::<usize>()
            .ok()?;
        let retries = self.retries.read(cx).value().trim().parse::<u32>().ok()?;
        let directory_value = self.directory.read(cx).value().to_string();
        let directory_before = self
            .baseline
            .download_dir
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        let proxy_value = self.proxy.read(cx).value().to_string();
        let (mode_before, proxy_before) = proxy_editor(&self.baseline.proxy);
        settings.proxy = if self.proxy_mode == mode_before && proxy_value == proxy_before {
            self.baseline.proxy.clone()
        } else {
            match self.proxy_mode {
                ProxyMode::System => ProxyConfig::System,
                ProxyMode::Direct => ProxyConfig::Direct,
                ProxyMode::Manual => {
                    let proxy = ProxyConfig::parse(self.proxy.read(cx).value().trim()).ok()?;
                    if !matches!(proxy, ProxyConfig::Manual { .. }) {
                        return None;
                    }
                    proxy
                }
            }
        };
        settings.max_parallel = parallel;
        settings.connections = (connections != 0).then_some(connections);
        settings.max_retries = retries;
        settings.download_dir = if directory_value == directory_before {
            self.baseline.download_dir.clone()
        } else {
            let directory = directory_value.trim();
            (!directory.is_empty()).then(|| PathBuf::from(directory))
        };
        settings.validate().ok()?;
        Some(settings)
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy(cx) || self.section == Section::Accounts {
            return;
        }
        let Some(edited) = self.edited(cx) else {
            self.error = Some("form-invalid-settings");
            cx.notify();
            return;
        };
        let latest = self.controller.read(cx).settings.clone();
        let Some(settings) = merge_edits(&self.baseline, &edited, &latest) else {
            self.error = Some("form-settings-changed");
            cx.notify();
            return;
        };
        self.error = None;
        self.pending = self.controller.update(cx, |controller, cx| {
            controller.submit(
                Command::UpdateSettingsIfUnchanged {
                    settings,
                    expected: Box::new(latest),
                },
                cx,
            )
        });
        cx.notify();
    }

    fn busy(&self, cx: &App) -> bool {
        self.pending.is_some()
            || self.startup.read(cx).busy()
            || self
                .credentials
                .as_ref()
                .is_some_and(|view| view.read(cx).busy())
    }

    fn prepare_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.busy(cx) {
            return false;
        }
        if let Some(view) = &self.credentials {
            view.update(cx, |view, cx| view.clear_password(window, cx));
        }
        true
    }

    fn select_section(&mut self, section: Section, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy(cx) {
            return;
        }
        if let Some(view) = &self.credentials {
            view.update(cx, |view, cx| view.clear_password(window, cx));
        }
        if section == Section::Accounts && self.credentials.is_none() {
            self.credentials =
                Some(cx.new(|cx| {
                    credentials::CredentialsView::new(self.controller.clone(), window, cx)
                }));
        }
        self.section = section;
        cx.notify();
    }

    fn general(&self, cx: &Context<Self>) -> AnyElement {
        let pending = self.pending.is_some();
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(crate::startup::controls(
                self.startup.clone(),
                &self.strings,
                pending,
                cx,
            ))
            .child(
                Button::new("settings-notifications")
                    .ghost()
                    .selected(self.settings.notifications)
                    .disabled(pending)
                    .label(self.strings.text("settings-notifications"))
                    .on_click(cx.listener(|form, _, _, cx| {
                        form.settings.notifications = !form.settings.notifications;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(self.strings.text("settings-notifications-note")),
            )
            .child(editable_field(
                "settings-directory",
                "settings-directory",
                &self.directory,
                &self.strings,
                pending,
            ))
            .child(
                div()
                    .text_sm()
                    .child(self.strings.text("settings-name-conflict")),
            )
            .child(
                div().flex().flex_wrap().gap_2().children(
                    [
                        (NameConflictDefault::Ask, "settings-name-ask"),
                        (NameConflictDefault::Number, "new-conflict-number"),
                    ]
                    .into_iter()
                    .enumerate()
                    .map(|(index, (choice, label))| {
                        Button::new(("settings-name-conflict", index))
                            .ghost()
                            .selected(self.settings.name_conflict == choice)
                            .disabled(pending)
                            .label(self.strings.text(label))
                            .on_click(cx.listener(move |form, _, _, cx| {
                                form.settings.name_conflict = choice;
                                cx.notify();
                            }))
                    }),
                ),
            )
            .into_any_element()
    }

    fn downloads(&self, cx: &Context<Self>) -> AnyElement {
        let pending = self.pending.is_some();
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(editable_field(
                "settings-parallel",
                "settings-parallel",
                &self.parallel,
                &self.strings,
                pending,
            ))
            .child(editable_field(
                "settings-retries",
                "settings-retries",
                &self.retries,
                &self.strings,
                pending,
            ))
            .child(
                div()
                    .text_sm()
                    .child(self.strings.text("settings-allocation")),
            )
            .child(
                div().flex().flex_wrap().gap_2().children(
                    [
                        (Allocation::Sparse, "settings-allocation-sparse"),
                        (Allocation::Full, "settings-allocation-full"),
                    ]
                    .into_iter()
                    .enumerate()
                    .map(|(index, (allocation, label))| {
                        Button::new(("settings-allocation", index))
                            .ghost()
                            .selected(self.settings.allocation == allocation)
                            .disabled(pending)
                            .label(self.strings.text(label))
                            .on_click(cx.listener(move |form, _, _, cx| {
                                form.settings.allocation = allocation;
                                cx.notify();
                            }))
                    }),
                ),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(self.strings.text("settings-allocation-note")),
            )
            .into_any_element()
    }

    fn connections(&self, cx: &Context<Self>) -> AnyElement {
        let pending = self.pending.is_some();
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(editable_field(
                "settings-connections",
                "new-connections",
                &self.connections,
                &self.strings,
                pending,
            ))
            .child(div().text_sm().child(self.strings.text("settings-proxy")))
            .child(
                div().flex().flex_wrap().gap_2().children(
                    [
                        (ProxyMode::System, "settings-proxy-system"),
                        (ProxyMode::Direct, "settings-proxy-direct"),
                        (ProxyMode::Manual, "settings-proxy-manual"),
                    ]
                    .into_iter()
                    .enumerate()
                    .map(|(index, (mode, label))| {
                        Button::new(("settings-proxy-mode", index))
                            .ghost()
                            .selected(self.proxy_mode == mode)
                            .disabled(pending)
                            .label(self.strings.text(label))
                            .on_click(cx.listener(move |form, _, _, cx| {
                                form.proxy_mode = mode;
                                cx.notify();
                            }))
                    }),
                ),
            )
            .when(self.proxy_mode == ProxyMode::Manual, |view| {
                view.child(editable_field(
                    "settings-proxy-address",
                    "settings-proxy-address",
                    &self.proxy,
                    &self.strings,
                    pending,
                ))
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(self.strings.text("settings-proxy-note")),
                )
            })
            .into_any_element()
    }

    fn appearance(&self, cx: &Context<Self>) -> AnyElement {
        let pending = self.pending.is_some();
        let themes = div().flex().flex_wrap().gap_2().children(
            [
                (Theme::System, "theme-system"),
                (Theme::Light, "theme-light"),
                (Theme::Dark, "theme-dark"),
            ]
            .into_iter()
            .enumerate()
            .map(|(index, (theme, label))| {
                Button::new(("theme", index))
                    .ghost()
                    .selected(self.settings.theme == theme)
                    .disabled(pending)
                    .label(self.strings.text(label))
                    .on_click(cx.listener(move |form, _, _, cx| {
                        form.settings.theme = theme;
                        cx.notify();
                    }))
            }),
        );
        let languages = div().flex().flex_wrap().gap_2().children(
            [
                ("zh-CN", "language-zh-cn"),
                ("en-US", "language-en-us"),
                ("zh-TW", "language-zh-tw"),
                ("ja-JP", "language-ja-jp"),
            ]
            .into_iter()
            .enumerate()
            .map(|(index, (locale, label))| {
                Button::new(("language", index))
                    .ghost()
                    .selected(self.settings.locale == locale)
                    .disabled(pending)
                    .label(self.strings.text(label))
                    .on_click(cx.listener(move |form, _, _, cx| {
                        form.settings.locale = locale.to_owned();
                        cx.notify();
                    }))
            }),
        );
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(div().text_sm().child(self.strings.text("settings-theme")))
            .child(themes)
            .child(
                div()
                    .text_sm()
                    .child(self.strings.text("settings-language")),
            )
            .child(languages)
            .into_any_element()
    }
}

fn merge_edits(baseline: &Settings, edited: &Settings, latest: &Settings) -> Option<Settings> {
    fn merge<T: PartialEq + Clone>(baseline: &T, edited: &T, latest: &mut T) -> bool {
        if baseline == edited {
            return true;
        }
        if latest != baseline && latest != edited {
            return false;
        }
        *latest = edited.clone();
        true
    }
    let mut result = latest.clone();
    macro_rules! fields {
        ($($field:ident),+ $(,)?) => {
            $(if !merge(&baseline.$field, &edited.$field, &mut result.$field) {
                return None;
            })+
        };
    }
    fields!(
        download_dir,
        max_parallel,
        connections,
        max_retries,
        allocation,
        proxy,
        name_conflict,
        notifications,
        theme,
        locale
    );
    Some(result)
}

impl Render for SettingsForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pending = self.busy(cx);
        let navigation = div()
            .flex()
            .flex_col()
            .gap_2()
            .w(px(150.))
            .flex_shrink_0()
            .children(
                [
                    (Section::General, "settings-section-general"),
                    (Section::Downloads, "settings-section-downloads"),
                    (Section::Connections, "settings-section-connections"),
                    (Section::Appearance, "settings-section-appearance"),
                    (Section::Accounts, "settings-section-accounts"),
                ]
                .into_iter()
                .enumerate()
                .map(|(index, (section, label))| {
                    Button::new(("settings-section", index))
                        .ghost()
                        .w_full()
                        .selected(self.section == section)
                        .disabled(pending)
                        .label(self.strings.text(label))
                        .on_click(cx.listener(move |form, _, window, cx| {
                            form.select_section(section, window, cx)
                        }))
                }),
            );
        let content = match self.section {
            Section::General => self.general(cx),
            Section::Downloads => self.downloads(cx),
            Section::Connections => self.connections(cx),
            Section::Appearance => self.appearance(cx),
            Section::Accounts => div().children(self.credentials.clone()).into_any_element(),
        };
        div()
            .flex()
            .flex_col()
            .gap_4()
            .w_full()
            .child(
                div().flex().gap_4().h(px(380.)).child(navigation).child(
                    div()
                        .id("settings-content")
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .overflow_y_scroll()
                        .child(content),
                ),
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
                    .justify_end()
                    .gap_2()
                    .when(self.error == Some("form-settings-changed"), |view| {
                        view.child(
                            Button::new("settings-reload")
                                .label(self.strings.text("settings-reload"))
                                .disabled(pending)
                                .on_click(
                                    cx.listener(|form, _, window, cx| form.reload(window, cx)),
                                ),
                        )
                    })
                    .child(
                        Button::new("settings-cancel")
                            .label(self.strings.text(if self.section == Section::Accounts {
                                "action-close"
                            } else {
                                "action-cancel"
                            }))
                            .disabled(pending)
                            .on_click(cx.listener(|form, _, window, cx| {
                                if form.prepare_close(window, cx) {
                                    window.close_dialog(cx);
                                }
                            })),
                    )
                    .when(self.section != Section::Accounts, |view| {
                        view.child(
                            Button::new("settings-save")
                                .primary()
                                .label(self.strings.text(if pending {
                                    "action-saving"
                                } else {
                                    "action-save"
                                }))
                                .disabled(pending || !self.controller.read(cx).connected)
                                .on_click(cx.listener(|form, _, _, cx| form.submit(cx))),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod tests;
