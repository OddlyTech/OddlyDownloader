use gpui_kit::TestAppContext;
use od_core::frontend::FrontendEvent;
use od_core::protocol::Event;

use super::super::tests::fixture;
use super::*;

#[gpui_kit::test]
fn settings_query_startup_without_writing_and_wait_for_the_reply_before_closing(
    cx: &mut TestAppContext,
) {
    let (controller, _, mut visual) = fixture(cx);
    let (frontend, port) = od_core::startup::channel();
    let startup = cx.new(|cx| crate::startup::StartupControl::new(Some(frontend), cx));
    controller.update(cx, |controller, _| controller.startup = startup.clone());
    let form = visual.update(|window, cx| cx.new(|cx| SettingsForm::new(controller, window, cx)));
    let request = port.requests.try_recv().unwrap();
    assert!(matches!(
        request.command,
        od_core::startup::StartupCommand::Read
    ));
    visual.update(|window, cx| {
        form.update(cx, |form, cx| {
            assert!(form.busy(cx));
            assert!(!form.prepare_close(window, cx));
        })
    });
    port.replies
        .try_send(od_core::startup::StartupReply {
            id: request.id,
            result: Err(od_core::startup::StartupError::Storage),
        })
        .unwrap();
    visual.run_until_parked();
    visual.update(|window, cx| {
        form.update(cx, |form, cx| {
            assert!(!form.busy(cx));
            assert!(form.startup.read(cx).state.is_none());
            assert!(form.prepare_close(window, cx));
        })
    });
    assert!(port.requests.is_empty());
}

#[gpui_kit::test]
fn settings_form_rejects_bad_limits_and_submits_all_download_options(cx: &mut TestAppContext) {
    let (controller, port, mut visual) = fixture(cx);
    let form = visual.update(|window, cx| cx.new(|cx| SettingsForm::new(controller, window, cx)));
    visual.update(|window, cx| {
        form.update(cx, |form, cx| {
            form.parallel
                .update(cx, |input, cx| input.set_value("0", window, cx));
            form.submit(cx);
            assert_eq!(form.error, Some("form-invalid-settings"));
            assert!(port.requests.is_empty());
            form.parallel
                .update(cx, |input, cx| input.set_value("4", window, cx));
            form.connections
                .update(cx, |input, cx| input.set_value("0", window, cx));
            form.proxy_mode = ProxyMode::Manual;
            form.proxy
                .update(cx, |input, cx| input.set_value("direct", window, cx));
            form.submit(cx);
            assert_eq!(form.error, Some("form-invalid-settings"));
            assert!(port.requests.is_empty());
            form.proxy.update(cx, |input, cx| {
                input.set_value("socks5h://localhost:1080", window, cx)
            });
            form.settings.theme = Theme::Dark;
            form.settings.locale = "en-US".into();
            form.settings.allocation = Allocation::Full;
            form.settings.notifications = true;
            form.submit(cx);
            form.submit(cx);
        })
    });
    assert_eq!(port.requests.len(), 1);
    let Command::UpdateSettingsIfUnchanged { settings, expected } =
        port.requests.try_recv().unwrap().command
    else {
        panic!("expected conditional settings command")
    };
    assert_eq!(*expected, Settings::default());
    assert_eq!(settings.max_parallel, 4);
    assert_eq!(settings.connections, None);
    assert_eq!(settings.download_dir, None);
    assert_eq!(settings.theme, Theme::Dark);
    assert_eq!(settings.locale, "en-US");
    assert_eq!(settings.allocation, Allocation::Full);
    assert!(settings.notifications);
    assert!(matches!(settings.proxy, ProxyConfig::Manual { .. }));
    assert!(settings.validate().is_ok());
}

#[gpui_kit::test]
fn settings_save_preserves_unedited_live_changes_and_sends_the_live_baseline(
    cx: &mut TestAppContext,
) {
    let (controller, port, mut visual) = fixture(cx);
    let baseline = Settings {
        download_dir: Some(" downloads ".into()),
        proxy: ProxyConfig::Manual {
            url: "HTTP://LOCALHOST:8080".into(),
        },
        ..Settings::default()
    };
    assert!(baseline.validate().is_ok());
    port.events
        .try_send(FrontendEvent::Engine(Event::SettingsChanged {
            settings: baseline.clone(),
        }))
        .unwrap();
    visual.run_until_parked();
    let form = visual.update(|window, cx| cx.new(|cx| SettingsForm::new(controller, window, cx)));
    let latest = Settings {
        theme: Theme::Dark,
        max_retries: 2,
        notifications: true,
        ..baseline.clone()
    };
    port.events
        .try_send(FrontendEvent::Engine(Event::SettingsChanged {
            settings: latest.clone(),
        }))
        .unwrap();
    visual.run_until_parked();
    visual.update(|window, cx| {
        form.update(cx, |form, cx| {
            form.parallel
                .update(cx, |input, cx| input.set_value("4", window, cx));
            form.submit(cx);
        })
    });
    let Command::UpdateSettingsIfUnchanged { settings, expected } =
        port.requests.try_recv().unwrap().command
    else {
        panic!("expected conditional settings command")
    };
    assert_eq!(*expected, latest);
    assert_eq!(settings.max_parallel, 4);
    assert_eq!(settings.theme, Theme::Dark);
    assert_eq!(settings.max_retries, 2);
    assert!(settings.notifications);
    assert_eq!(settings.download_dir, baseline.download_dir);
    assert_eq!(settings.proxy, baseline.proxy);
}

#[gpui_kit::test]
fn overlapping_settings_edits_require_reload_and_late_server_conflicts_preserve_input(
    cx: &mut TestAppContext,
) {
    let (controller, port, mut visual) = fixture(cx);
    let form =
        visual.update(|window, cx| cx.new(|cx| SettingsForm::new(controller.clone(), window, cx)));
    let latest = Settings {
        max_parallel: 7,
        ..Settings::default()
    };
    port.events
        .try_send(FrontendEvent::Engine(Event::SettingsChanged {
            settings: latest.clone(),
        }))
        .unwrap();
    visual.run_until_parked();
    visual.update(|window, cx| {
        form.update(cx, |form, cx| {
            form.parallel
                .update(cx, |input, cx| input.set_value("4", window, cx));
            form.submit(cx);
            assert_eq!(form.error, Some("form-settings-changed"));
            assert_eq!(form.parallel.read(cx).value().as_str(), "4");
            assert!(port.requests.is_empty());
            form.reload(window, cx);
            assert_eq!(form.parallel.read(cx).value().as_str(), "7");
            assert_eq!(form.baseline, latest);
            assert!(form.error.is_none());
            form.retries
                .update(cx, |input, cx| input.set_value("2", window, cx));
            form.submit(cx);
        })
    });
    let request = port.requests.try_recv().unwrap();
    port.events
        .try_send(FrontendEvent::Reply {
            id: request.id,
            result: Err(CommandError::Conflict),
        })
        .unwrap();
    visual.run_until_parked();
    form.read_with(cx, |form, cx| {
        assert!(form.pending.is_none());
        assert_eq!(form.error, Some("form-settings-changed"));
        assert_eq!(form.retries.read(cx).value().as_str(), "2");
    });
    controller.read_with(cx, |controller, _| assert!(controller.error.is_none()));
    assert!(port.requests.is_empty());
}
