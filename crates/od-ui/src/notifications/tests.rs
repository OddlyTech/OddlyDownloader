use gpui_kit::{AppContext as _, Entity, TestAppContext};
use od_core::frontend::{FrontendEvent, ServicePort};
use od_core::protocol::Event;
use od_core::settings::Settings;

use super::*;
use crate::desktop::{Controller, DesktopOptions};
use crate::localization::Language;

fn task(id: TaskId, revision: u64, state: TaskState) -> TaskSnapshot {
    TaskSnapshot {
        id,
        revision,
        state,
        source: "https://example.test/source?token=private".into(),
        save_dir: "downloads".into(),
        file_name: format!("文件-{id}.bin"),
        category_id: 6,
        queue_id: 1,
        total_bytes: Some(1024),
        done_bytes: 1024,
        created_at: 1,
        finished_at: (state == TaskState::Completed).then_some(2),
        error_code: None,
        options: Default::default(),
        has_request_headers: true,
    }
}

fn fixture(cx: &mut TestAppContext) -> (Entity<Controller>, ServicePort) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        cx.set_app_identity("com.oddlydownloader.app", "OddlyDownloader");
    });
    let (frontend, port) = od_core::frontend::channel();
    let controller = cx.new(|cx| {
        Controller::new(
            frontend,
            DesktopOptions {
                settings: Settings::default(),
                download_dir: None,
                tray: false,
                show_window: false,
                startup: None,
            },
            cx,
        )
    });
    let weak = controller.downgrade();
    cx.update(|cx| {
        cx.on_system_notification_response(move |response, cx| {
            let _ = weak.update(cx, |controller, cx| {
                controller.notification_response(response, cx)
            });
        })
    });
    publish(
        &port,
        Event::Snapshot {
            tasks: vec![task(1, 1, TaskState::Running)],
            settings: Settings {
                notifications: true,
                ..Default::default()
            },
        },
        cx,
    );
    (controller, port)
}

fn publish(port: &ServicePort, event: Event, cx: &TestAppContext) {
    port.events.try_send(FrontendEvent::Engine(event)).unwrap();
    cx.run_until_parked();
}

fn complete(port: &ServicePort, cx: &TestAppContext) -> SystemNotification {
    publish(
        port,
        Event::TaskChanged {
            task: Box::new(task(1, 2, TaskState::Completed)),
        },
        cx,
    );
    cx.shown_system_notifications().last().unwrap().clone()
}

#[gpui_kit::test]
fn subscription_transitions_survive_early_replies_and_never_replay_history(
    cx: &mut TestAppContext,
) {
    let (controller, port) = fixture(cx);
    assert!(cx.shown_system_notifications().is_empty());
    let request = controller
        .update(cx, |controller, cx| {
            controller.submit(Command::Info { id: 1 }, cx)
        })
        .unwrap();
    port.requests.try_recv().unwrap();
    port.events
        .try_send(FrontendEvent::Reply {
            id: request,
            result: Ok(Response::Task {
                task: Box::new(task(1, 2, TaskState::Completed)),
            }),
        })
        .unwrap();
    cx.run_until_parked();
    assert!(cx.shown_system_notifications().is_empty());
    let notice = complete(&port, cx);
    assert_eq!(notice.actions.len(), 2);
    complete(&port, cx);
    publish(
        &port,
        Event::TaskChanged {
            task: Box::new(task(1, 1, TaskState::Running)),
        },
        cx,
    );
    assert_eq!(cx.shown_system_notifications().len(), 1);
    publish(
        &port,
        Event::Snapshot {
            tasks: vec![task(1, 2, TaskState::Completed)],
            settings: Settings {
                notifications: true,
                ..Default::default()
            },
        },
        cx,
    );
    assert_eq!(cx.shown_system_notifications().len(), 1);
    assert!(cx.delivered_system_notifications().is_empty());
    publish(
        &port,
        Event::TaskChanged {
            task: Box::new(task(1, 3, TaskState::Removed)),
        },
        cx,
    );
    publish(
        &port,
        Event::TaskChanged {
            task: Box::new(task(1, 4, TaskState::Completed)),
        },
        cx,
    );
    assert_eq!(cx.shown_system_notifications().len(), 1);
}

#[gpui_kit::test]
fn completion_buttons_send_one_correlated_read_and_disconnect_cancels_late_open(
    cx: &mut TestAppContext,
) {
    let (controller, port) = fixture(cx);
    let notice = complete(&port, cx);
    let response = SystemNotificationResponse {
        tag: notice.tag,
        action_id: Some("reveal".into()),
    };
    cx.simulate_system_notification_response(response.clone());
    cx.simulate_system_notification_response(response);
    assert_eq!(port.requests.len(), 1);
    let request = port.requests.try_recv().unwrap();
    assert!(matches!(
        request.command,
        Command::ResolveTaskFile { id: 1, revision: 2 }
    ));
    controller.read_with(cx, |controller, _| {
        assert_eq!(controller.notifications.pending.len(), 1)
    });
    port.events.try_send(FrontendEvent::Disconnected).unwrap();
    cx.run_until_parked();
    port.events
        .try_send(FrontendEvent::Reply {
            id: request.id,
            result: Ok(Response::TaskFile {
                id: 1,
                revision: 2,
                path: "downloads/文件-1.bin".into(),
            }),
        })
        .unwrap();
    cx.run_until_parked();
    controller.read_with(cx, |controller, _| {
        assert!(controller.notifications.pending.is_empty())
    });
    assert!(port.requests.is_empty());
}

#[gpui_kit::test]
fn removed_tasks_disabled_notifications_and_unknown_actions_cannot_open_files(
    cx: &mut TestAppContext,
) {
    let (controller, port) = fixture(cx);
    let notice = complete(&port, cx);
    cx.simulate_system_notification_response(SystemNotificationResponse {
        tag: notice.tag.clone(),
        action_id: Some("run-anything".into()),
    });
    assert!(port.requests.is_empty());
    cx.simulate_system_notification_response(SystemNotificationResponse {
        tag: notice.tag.clone(),
        action_id: Some("reveal".into()),
    });
    let request = port.requests.try_recv().unwrap();
    publish(
        &port,
        Event::TaskChanged {
            task: Box::new(task(1, 3, TaskState::Removed)),
        },
        cx,
    );
    port.events
        .try_send(FrontendEvent::Reply {
            id: request.id,
            result: Ok(Response::TaskFile {
                id: 1,
                revision: 2,
                path: "downloads/文件-1.bin".into(),
            }),
        })
        .unwrap();
    cx.run_until_parked();
    controller.read_with(cx, |controller, _| {
        assert_eq!(controller.error, Some("error-conflict"))
    });
    publish(
        &port,
        Event::TaskChanged {
            task: Box::new(task(1, 4, TaskState::Running)),
        },
        cx,
    );
    publish(
        &port,
        Event::TaskChanged {
            task: Box::new(task(1, 5, TaskState::Completed)),
        },
        cx,
    );
    let notice = cx.shown_system_notifications().last().unwrap().clone();
    publish(
        &port,
        Event::SettingsChanged {
            settings: Settings::default(),
        },
        cx,
    );
    cx.simulate_system_notification_response(SystemNotificationResponse {
        tag: notice.tag,
        action_id: Some("open".into()),
    });
    assert!(port.requests.is_empty());
    assert!(cx.delivered_system_notifications().is_empty());
}

#[gpui_kit::test]
fn notifications_follow_retries_use_four_locales_and_hide_request_data(cx: &mut TestAppContext) {
    cx.update(|cx| cx.set_app_identity("com.oddlydownloader.app", "OddlyDownloader"));
    let strings = [
        Language::ZhCn,
        Language::EnUs,
        Language::ZhTw,
        Language::JaJp,
    ];
    for language in strings {
        let mut book = Notifications::default();
        let strings = Localizer::new(language);
        cx.update(|cx| {
            book.snapshot(&[task(2, 1, TaskState::Running)], cx);
            let mut failed = task(2, 2, TaskState::Failed);
            failed.error_code = Some("https://host.invalid/?password=private".into());
            book.observe(&failed, true, 0, &strings, cx);
        });
        let failed = cx.shown_system_notifications().last().unwrap().clone();
        assert!(failed.actions.is_empty());
        assert!(!format!("{failed:?}").contains("private"));
        assert!(!failed.title.contains("notification-"));
        cx.update(|cx| {
            book.observe(&task(2, 3, TaskState::Running), true, 1, &strings, cx);
            book.observe(&task(2, 4, TaskState::Completed), true, 2, &strings, cx);
            assert!(
                book.activate(
                    &SystemNotificationResponse {
                        tag: failed.tag,
                        action_id: None
                    },
                    3,
                    cx
                )
                .is_none()
            );
        });
    }
    assert_eq!(cx.shown_system_notifications().len(), 8);
}

#[gpui_kit::test]
fn notification_cache_is_bounded_and_expired_or_foreign_tags_are_ignored(cx: &mut TestAppContext) {
    cx.update(|cx| cx.set_app_identity("com.oddlydownloader.app", "OddlyDownloader"));
    let mut book = Notifications::default();
    let strings = Localizer::new(Language::EnUs);
    cx.update(|cx| {
        book.snapshot(
            &(1..=40)
                .map(|id| task(id, 1, TaskState::Running))
                .collect::<Vec<_>>(),
            cx,
        );
        for id in 1..=40 {
            book.observe(&task(id, 2, TaskState::Completed), true, 0, &strings, cx);
        }
    });
    assert_eq!(cx.delivered_system_notifications().len(), MAX_NOTICES);
    let notices = cx.shown_system_notifications();
    cx.update(|cx| {
        assert!(
            book.activate(
                &SystemNotificationResponse {
                    tag: notices[0].tag.clone(),
                    action_id: None
                },
                1,
                cx
            )
            .is_none()
        );
        assert!(
            book.activate(
                &SystemNotificationResponse {
                    tag: "other-session-40-2".into(),
                    action_id: Some("open".into())
                },
                1,
                cx
            )
            .is_none()
        );
        assert!(
            book.activate(
                &SystemNotificationResponse {
                    tag: notices.last().unwrap().tag.clone(),
                    action_id: None
                },
                LIFETIME_MS,
                cx
            )
            .is_none()
        );
    });
    assert!(cx.delivered_system_notifications().is_empty());
}

#[test]
fn file_action_accepts_only_the_checked_path_and_current_completed_revision() {
    let current = task(7, 3, TaskState::Completed);
    let path = current.save_dir.join(&current.file_name);
    for action in [Action::Open, Action::Reveal] {
        let activation = Activation {
            task: 7,
            revision: 3,
            action,
        };
        let reply = Ok(Response::TaskFile {
            id: 7,
            revision: 3,
            path: path.clone(),
        });
        assert_eq!(
            activation.resolve(&reply, Some(&current)).unwrap(),
            (action, path.clone())
        );
        assert_eq!(
            activation
                .resolve(&reply, Some(&task(7, 4, TaskState::Removed)))
                .unwrap_err(),
            CommandError::Conflict
        );
        assert_eq!(
            activation.resolve(&reply, None).unwrap_err(),
            CommandError::NotFound
        );
        assert_eq!(
            activation
                .resolve(&Err(CommandError::Storage), Some(&current))
                .unwrap_err(),
            CommandError::Storage
        );
        let wrong = Ok(Response::TaskFile {
            id: 7,
            revision: 3,
            path: "unrelated.exe".into(),
        });
        assert_eq!(
            activation.resolve(&wrong, Some(&current)).unwrap_err(),
            CommandError::Conflict
        );
    }
}
