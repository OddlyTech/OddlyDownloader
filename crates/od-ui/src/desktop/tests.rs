use gpui_kit::{EntityInputHandler as _, Modifiers, TestAppContext, VisualTestContext};
use od_core::frontend::ServicePort;
use od_core::model::TaskSnapshot;

use super::*;

#[gpui_kit::test]
fn notification_body_reveals_the_task_and_resets_the_visible_search(cx: &mut TestAppContext) {
    let (controller, port) = controller(cx);
    cx.update(|cx| {
        cx.set_app_identity("com.oddlydownloader.app", "OddlyDownloader");
        cx.set_global(DesktopState {
            controller: controller.clone(),
        });
    });
    snapshot(&port, 3, cx);
    publish(
        &port,
        FrontendEvent::Engine(Event::SettingsChanged {
            settings: Settings {
                notifications: true,
                ..Default::default()
            },
        }),
        cx,
    );
    let (view, mut visual) = window(controller.clone(), cx);
    visual.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.search.update(cx, |input, cx| {
                input.set_value("does not match", window, cx)
            });
            view.details = false;
        })
    });
    visual.run_until_parked();
    controller.update(cx, |controller, cx| {
        controller.list.set_query("does not match");
        controller.list.set_filter(Filter::Category(99));
        cx.notify();
    });
    let mut finished = task(2);
    finished.state = TaskState::Completed;
    finished.revision = 2;
    publish(
        &port,
        FrontendEvent::Engine(Event::TaskChanged {
            task: Box::new(finished),
        }),
        cx,
    );
    let notice = cx.shown_system_notifications().last().unwrap().clone();
    controller.update(cx, |controller, cx| {
        controller.notification_response(
            gpui_kit::SystemNotificationResponse {
                tag: notice.tag,
                action_id: None,
            },
            cx,
        )
    });
    visual.run_until_parked();
    visual.update(|_, cx| {
        assert_eq!(view.read(cx).search.read(cx).value().as_str(), "");
        assert!(view.read(cx).details);
        let controller = controller.read(cx);
        assert_eq!(controller.list.focused, Some(2));
        assert_eq!(controller.list.selected, BTreeSet::from([2]));
        assert_eq!(controller.list.visible.len(), 3);
        assert!(controller.requested_task.is_none());
    });
    assert!(port.requests.is_empty());
}

fn controller(cx: &mut TestAppContext) -> (Entity<Controller>, ServicePort) {
    cx.update(gpui_kit::init);
    let (frontend, port) = od_core::frontend::channel();
    let controller = cx.new(|cx| {
        Controller::new(
            frontend,
            DesktopOptions {
                settings: Settings::default(),
                download_dir: Some(PathBuf::from("platform-downloads")),
                tray: false,
                show_window: true,
                startup: None,
            },
            cx,
        )
    });
    (controller, port)
}

fn task(id: TaskId) -> TaskSnapshot {
    TaskSnapshot {
        id,
        source: "https://example.test/file".into(),
        save_dir: "downloads".into(),
        file_name: if id == 42 {
            "你好-file.bin".into()
        } else {
            format!("file-{id:05}.bin")
        },
        state: TaskState::Running,
        category_id: 6,
        queue_id: 1,
        total_bytes: Some(1024),
        done_bytes: 128,
        created_at: id,
        finished_at: None,
        error_code: None,
        revision: 1,
        options: Default::default(),
        has_request_headers: false,
    }
}

fn publish(port: &ServicePort, event: FrontendEvent, cx: &TestAppContext) {
    port.events.try_send(event).unwrap();
    cx.run_until_parked();
}

fn snapshot(port: &ServicePort, count: i64, cx: &TestAppContext) {
    publish(
        port,
        FrontendEvent::Engine(Event::Snapshot {
            tasks: (1..=count).map(task).collect(),
            settings: Settings::default(),
        }),
        cx,
    );
}

fn window(
    controller: Entity<Controller>,
    cx: &TestAppContext,
) -> (Entity<DesktopView>, VisualTestContext) {
    let (window, view) = cx.update(|cx| {
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Default::default(),
                    size(px(1240.), px(800.)),
                ))),
                ..Default::default()
            },
            cx,
            |window, cx| cx.new(|cx| DesktopView::new(controller, window, cx)),
        )
        .unwrap()
    });
    let mut visual = VisualTestContext::from_window(window, cx);
    visual.update(|window, cx| window.draw(cx).clear(cx));
    (view, visual)
}

#[gpui_kit::test]
fn bulk_commands_are_bounded_correlated_and_never_duplicated(cx: &mut TestAppContext) {
    let (controller, port) = controller(cx);
    snapshot(&port, 40, cx);
    controller.update(cx, |controller, cx| {
        controller.bulk(TaskAction::Pause, true, cx);
        controller.bulk(TaskAction::Pause, true, cx);
        assert_eq!(controller.pending.len(), 40);
    });
    assert_eq!(port.requests.len(), 16);
    let mut seen = BTreeSet::new();
    while let Ok(request) = port.requests.try_recv() {
        let Command::Pause { id } = request.command else {
            panic!("unexpected command");
        };
        assert!(seen.insert(id), "a task was sent more than once");
        publish(
            &port,
            FrontendEvent::Reply {
                id: request.id,
                result: Ok(Response::Ack),
            },
            cx,
        );
        assert!(port.requests.len() <= 16);
    }
    assert_eq!(seen.len(), 40);
    controller.read_with(cx, |controller, _| {
        assert!(controller.pending.is_empty());
        assert!(controller.pending_tasks.is_empty());
    });
}

#[gpui_kit::test]
fn disconnect_and_snapshot_recovery_do_not_replay_an_uncertain_command(cx: &mut TestAppContext) {
    let (controller, port) = controller(cx);
    snapshot(&port, 1, cx);
    let request = controller
        .update(cx, |controller, cx| {
            controller.submit(Command::Pause { id: 1 }, cx)
        })
        .unwrap();
    assert_eq!(port.requests.try_recv().unwrap().id, request);
    publish(&port, FrontendEvent::Disconnected, cx);
    assert!(
        controller
            .update(cx, |controller, cx| controller
                .submit(Command::Start { id: 1 }, cx))
            .is_none()
    );
    publish(
        &port,
        FrontendEvent::Reply {
            id: request,
            result: Err(CommandError::Unavailable),
        },
        cx,
    );
    snapshot(&port, 1, cx);
    assert!(port.requests.is_empty());
    controller.read_with(cx, |controller, _| {
        assert!(controller.connected);
        assert!(!controller.busy(1));
        assert_eq!(controller.error, Some("error-outcome-unknown"));
    });
}

#[gpui_kit::test]
fn settings_follow_events_and_clearing_a_directory_restores_the_platform_default(
    cx: &mut TestAppContext,
) {
    let (controller, port) = controller(cx);
    snapshot(&port, 0, cx);
    let original = Settings {
        download_dir: Some("custom-downloads".into()),
        ..Settings::default()
    };
    let request = controller
        .update(cx, |controller, cx| {
            controller.submit(
                Command::UpdateSettings {
                    settings: original.clone(),
                },
                cx,
            )
        })
        .unwrap();
    port.requests.try_recv().unwrap();
    publish(
        &port,
        FrontendEvent::Engine(Event::SettingsChanged {
            settings: original.clone(),
        }),
        cx,
    );
    assert_eq!(
        controller.read_with(cx, |controller, _| controller.download_dir.clone()),
        Some("custom-downloads".into())
    );
    let latest = Settings {
        locale: "en-US".into(),
        ..Settings::default()
    };
    publish(
        &port,
        FrontendEvent::Engine(Event::SettingsChanged {
            settings: latest.clone(),
        }),
        cx,
    );
    publish(
        &port,
        FrontendEvent::Reply {
            id: request,
            result: Ok(Response::Settings { settings: original }),
        },
        cx,
    );
    controller.read_with(cx, |controller, _| {
        assert_eq!(controller.settings, latest);
        assert_eq!(controller.download_dir, Some("platform-downloads".into()));
        assert_eq!(controller.strings.text("action-new"), "New download");
    });
}

#[gpui_kit::test]
fn quit_discards_unsent_bulk_work_and_waits_for_shutdown_acknowledgement(cx: &mut TestAppContext) {
    let (controller, port) = controller(cx);
    snapshot(&port, 40, cx);
    controller.update(cx, |controller, cx| {
        controller.bulk(TaskAction::Pause, true, cx);
        controller.quit(cx);
        assert!(controller.quitting);
        assert_eq!(controller.pending.len(), 17);
    });
    let first = port.requests.try_recv().unwrap();
    publish(
        &port,
        FrontendEvent::Reply {
            id: first.id,
            result: Ok(Response::Ack),
        },
        cx,
    );
    let mut shutdown = None;
    while let Ok(request) = port.requests.try_recv() {
        if matches!(request.command, Command::Shutdown) {
            shutdown = Some(request.id);
        }
    }
    let shutdown = shutdown.expect("shutdown must follow the already-sent commands");
    publish(
        &port,
        FrontendEvent::Reply {
            id: shutdown,
            result: Err(CommandError::Storage),
        },
        cx,
    );
    controller.read_with(cx, |controller, _| {
        assert!(!controller.quitting);
        assert_eq!(controller.error, Some("error-storage"));
        assert!(!controller.busy(40));
    });
}

#[gpui_kit::test]
fn virtual_task_window_handles_keyboard_selection_search_and_locale_changes(
    cx: &mut TestAppContext,
) {
    let (controller, port) = controller(cx);
    snapshot(&port, 10_000, cx);
    let (view, mut visual) = window(controller.clone(), cx);
    #[cfg(debug_assertions)]
    assert!(visual.debug_bounds("real-task-list").unwrap().size.height > px(200.));
    visual.simulate_keystrokes("home down shift-down");
    assert_eq!(
        controller.read_with(cx, |controller, _| controller.list.selected.clone()),
        BTreeSet::from([9999, 9998])
    );
    visual.simulate_keystrokes("end");
    assert_eq!(
        controller.read_with(cx, |controller, _| controller.list.focused),
        Some(1)
    );
    visual.dispatch_action(FocusSearch);
    visual.simulate_input("你好");
    assert_eq!(
        controller.read_with(cx, |controller, _| controller.list.visible.clone()),
        vec![42]
    );
    let updated = Settings {
        locale: "ja-JP".into(),
        theme: ThemeSetting::Dark,
        ..Settings::default()
    };
    publish(
        &port,
        FrontendEvent::Engine(Event::SettingsChanged { settings: updated }),
        cx,
    );
    visual.update(|window, cx| window.draw(cx).clear(cx));
    assert_eq!(view.read_with(cx, |view, _| view.locale.clone()), "ja-JP");
    assert_eq!(
        view.read_with(cx, |view, cx| view.search.read(cx).value().to_string()),
        "你好"
    );
    assert_eq!(visual.window_title().as_deref(), Some("OddlyDownloader"));
}

#[gpui_kit::test]
fn input_composition_commit_and_backspace_work_in_a_virtual_window(cx: &mut TestAppContext) {
    let (controller, port) = controller(cx);
    snapshot(&port, 50, cx);
    let (view, mut visual) = window(controller, cx);
    visual.dispatch_action(FocusSearch);
    let search = view.read_with(cx, |view, _| view.search.clone());
    visual.update(|window, cx| {
        search.update(cx, |input, cx| {
            input.replace_and_mark_text_in_range(None, "nihao", Some(5..5), window, cx);
            assert_eq!(input.marked_text_range(window, cx), Some(0..5));
            input.replace_text_in_range(None, "你好😀", window, cx);
            assert_eq!(input.marked_text_range(window, cx), None);
        })
    });
    visual.run_until_parked();
    visual.simulate_keystrokes("backspace");
    assert_eq!(
        search.read_with(cx, |input, _| input.value().to_string()),
        "你好"
    );
    visual.simulate_click(gpui_kit::point(px(50.), px(50.)), Modifiers::none());
}
