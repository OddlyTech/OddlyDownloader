use super::*;
use od_core::creation::ConflictKind;

impl NewForm {
    pub(super) fn choose_creation(
        &mut self,
        choice: CreationChoice,
        remember_numbering: bool,
        cx: &mut Context<Self>,
    ) {
        if self.pending.is_some() {
            return;
        }
        let Some(task) = self.submitted.clone() else {
            return;
        };
        self.error = None;
        self.pending = self.controller.update(cx, |controller, cx| {
            controller.submit(
                Command::CreateTask {
                    task,
                    choice,
                    remember_numbering,
                },
                cx,
            )
        });
        cx.notify();
    }

    pub(super) fn conflict_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let conflict = self
            .conflict
            .as_ref()
            .expect("conflict view needs a conflict");
        let pending = self.pending.is_some() || !self.controller.read(cx).connected;
        div()
            .flex()
            .flex_col()
            .gap_4()
            .w_full()
            .child(description(conflict, &self.strings))
            .when(
                self.submitted
                    .as_ref()
                    .is_some_and(|task| !task.headers.is_empty()),
                |view| {
                    view.child(
                        div()
                            .text_sm()
                            .child(self.strings.text("new-headers-conflict-note")),
                    )
                },
            )
            .child(
                Button::new("conflict-remember")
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
                        Button::new("conflict-cancel")
                            .label(self.strings.text("action-cancel"))
                            .disabled(self.pending.is_some())
                            .on_click(cx.listener(|form, _, window, cx| form.close(window, cx))),
                    )
                    .child(
                        Button::new("conflict-edit")
                            .label(self.strings.text("new-conflict-edit"))
                            .disabled(self.pending.is_some())
                            .on_click(cx.listener(|form, _, window, cx| {
                                form.clear_header_values(window, cx);
                                form.conflict = None;
                                form.submitted = None;
                                form.error = None;
                                form.remember_numbering = false;
                                cx.notify();
                            })),
                    )
                    .child(choice_buttons(
                        conflict,
                        &self.strings,
                        pending,
                        self.remember_numbering,
                        Self::choose_creation,
                        cx,
                    )),
            )
            .into_any_element()
    }
}

pub(super) fn description(conflict: &NameConflict, strings: &Localizer) -> AnyElement {
    let reason = match conflict.kind {
        ConflictKind::Task => "new-conflict-task",
        ConflictKind::File => "new-conflict-file",
        ConflictKind::Partial => "new-conflict-partial",
        ConflictKind::Other => "new-conflict-other",
    };
    div()
        .flex()
        .flex_col()
        .gap_4()
        .w_full()
        .child(
            div()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .child(conflict.file_name.clone()),
        )
        .child(
            div()
                .text_sm()
                .child(crate::model::display_path(&conflict.save_dir)),
        )
        .child(div().text_sm().child(strings.text(reason)))
        .when(
            conflict.can_resume && conflict.existing_task.is_some(),
            |view| {
                view.child(
                    div()
                        .text_sm()
                        .child(strings.text("new-conflict-resume-note")),
                )
            },
        )
        .when(
            conflict.can_resume
                && conflict.existing_task.is_none()
                && conflict.kind == ConflictKind::Partial,
            |view| {
                view.child(
                    div()
                        .text_sm()
                        .child(strings.text("new-conflict-continue-note")),
                )
            },
        )
        .when(conflict.overwrite.is_some(), |view| {
            view.child(
                div()
                    .text_sm()
                    .child(strings.text("new-conflict-overwrite-note")),
            )
        })
        .into_any_element()
}

pub(super) fn choice_buttons<E: 'static>(
    conflict: &NameConflict,
    strings: &Localizer,
    pending: bool,
    remember: bool,
    choose: fn(&mut E, CreationChoice, bool, &mut Context<E>),
    cx: &Context<E>,
) -> AnyElement {
    let mut choices = Vec::new();
    if conflict.can_resume {
        if let Some(existing) = conflict.existing_task {
            choices.push((
                "conflict-resume",
                "new-conflict-resume",
                CreationChoice::Resume {
                    id: existing.id,
                    revision: existing.revision,
                },
            ));
        } else if conflict.kind == ConflictKind::Partial {
            choices.push((
                "conflict-continue",
                "new-conflict-continue",
                CreationChoice::ContinuePartial,
            ));
        }
    }
    if let Some(original) = conflict.overwrite {
        choices.push((
            "conflict-overwrite",
            "new-conflict-overwrite",
            CreationChoice::Overwrite {
                original,
                existing: conflict.existing_task,
            },
        ));
    }
    choices.push((
        "conflict-number",
        "new-conflict-number",
        CreationChoice::Number,
    ));
    div()
        .flex()
        .flex_wrap()
        .gap_2()
        .children(choices.into_iter().map(|(id, label, choice)| {
            Button::new(id)
                .label(strings.text(label))
                .disabled(pending)
                .when(choice == CreationChoice::Number, |button| button.primary())
                .on_click(cx.listener(move |form, _, _, cx| {
                    choose(
                        form,
                        choice,
                        remember && choice == CreationChoice::Number,
                        cx,
                    );
                }))
        }))
        .into_any_element()
}
