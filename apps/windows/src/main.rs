#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {
    eprintln!("Toaster Mic für Windows läuft nur unter Windows.");
}

#[cfg(windows)]
fn main() {
    app::run();
}

#[cfg(windows)]
mod app {
    use std::cell::RefCell;
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::rc::Rc;
    use std::time::Duration;

    use slint::{ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel};
    use toaster_dsp::{NoiseLevel, Studio};
    use toaster_windows::audio::{self, Endpoint};
    use toaster_windows::link::{self, Link, LinkConfig, LinkEvent, LinkStatus};
    use toaster_windows::monitor::{self, MicMonitor};
    use toaster_windows::receiver::{Config, Receiver, WakeConfig};
    use toaster_windows::settings::{Pairing, Settings};
    use toaster_windows::{app_icon_rgba, icon_rgba, system};
    use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

    slint::include_modules!();

    /// Always-On: pause before a new attempt after a failed start or a
    /// broken receiver (e.g. CABLE Input missing, network adapter gone).
    const RETRY_DELAY: Duration = Duration::from_secs(3);
    /// Always-On: keep the microphone this long after the last program
    /// released it (programs reopen it when their settings change).
    const LINGER: Duration = Duration::from_secs(4);

    const UNPAIRED_TEXT: &str = "Die Kopplung wurde am Handy aufgehoben. Always-On ist aus.";

    struct Tray {
        icon: TrayIcon,
        menu: Menu,
        /// Always-On is part of the menu (not during a manual connection).
        always_on_shown: bool,
        mute: CheckMenuItem,
        always_on: CheckMenuItem,
        connect: MenuItem,
    }

    struct App {
        ui: MainWindow,
        settings: Settings,
        devices: Vec<Endpoint>,
        receiver: Option<Receiver>,
        /// The receiver was started with "Verbinden", not by Always-On.
        manual: bool,
        /// Connect again by hand once the current receiver has shut down.
        reconnect: bool,
        /// The phone removed this PC: say so once disconnected.
        unpaired: bool,
        /// Phone address the receiver used at the last tick.
        seen_phone: Option<Ipv4Addr>,
        busy: bool,
        quitting: bool,
        ui_timer: Timer,
        tick_timer: Timer,
        retry_timer: Timer,
        linger_timer: Timer,
        /// Always-On: contact with the phone, exists while the switch is on.
        link: Option<Link>,
        /// Always-On: watches for programs that record from CABLE Output.
        monitor: Option<MicMonitor>,
        mic_in_use: bool,
        /// Disconnected by hand: Always-On waits until the program that
        /// currently records has released the microphone.
        held: bool,
        /// Why the last automatic start failed.
        auto_error: Option<String>,
        tray: Option<Tray>,
    }

    thread_local! {
        static APP: RefCell<Option<Rc<RefCell<App>>>> = const { RefCell::new(None) };
    }

    fn with<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
        let app = APP.with(|a| a.borrow().clone())?;
        let mut guard = app.try_borrow_mut().ok()?;
        Some(f(&mut guard))
    }

    /// Run `f` on the UI thread with the app state.
    fn post(f: impl FnOnce(&mut App) + Send + 'static) {
        let _ = slint::invoke_from_event_loop(move || {
            with(f);
        });
    }

    pub fn run() {
        let start_hidden = std::env::args().any(|a| a == "--tray");
        if !system::claim_single_instance() {
            return;
        }
        let settings = Settings::load();
        let ui = MainWindow::new().expect("Fenster");
        let icon = slint::Image::from_rgba8(slint::SharedPixelBuffer::clone_from_slice(&app_icon_rgba(64), 64, 64));
        ui.set_app_icon(icon);
        ui.set_version(env!("CARGO_PKG_VERSION").into());
        ui.set_host(settings.host.clone().into());
        ui.set_gain(settings.gain as f32);
        ui.set_gain_text(gain_text(settings.gain).into());
        ui.set_muted(settings.muted);
        ui.set_always_on(settings.always_on);

        let app = Rc::new(RefCell::new(App {
            ui: ui.clone_strong(),
            settings,
            devices: Vec::new(),
            receiver: None,
            manual: false,
            reconnect: false,
            unpaired: false,
            seen_phone: None,
            busy: false,
            quitting: false,
            ui_timer: Timer::default(),
            tick_timer: Timer::default(),
            retry_timer: Timer::default(),
            linger_timer: Timer::default(),
            link: None,
            monitor: None,
            mic_in_use: false,
            held: false,
            auto_error: None,
            tray: None,
        }));
        APP.with(|a| *a.borrow_mut() = Some(app.clone()));

        ui.on_connect_clicked(|| {
            with(|a| a.toggle_connection());
        });
        ui.on_open_settings(|| {
            with(|a| a.open_settings());
        });
        ui.on_save_settings(|| {
            with(|a| a.save_settings_page());
        });
        ui.on_cancel_settings(|| {
            with(|a| a.ui.set_settings_page(false));
        });
        ui.on_gain_edited(|v| {
            with(|a| a.set_gain(v as f64));
        });
        ui.on_mute_edited(|m| {
            with(|a| a.set_muted(m));
        });
        ui.on_unpair(|| {
            with(|a| a.unpair());
        });
        ui.on_always_on_toggled(|v| {
            with(|a| a.set_always_on(v));
        });
        ui.on_host_edited(|t| {
            with(|a| a.host_edited(t.as_str()));
        });
        ui.window().on_close_requested(|| {
            with(|a| a.hide_window());
            slint::CloseRequestResponse::HideWindow
        });

        with(|a| {
            a.tray = build_tray(a.settings.muted, a.settings.always_on);
            // Connecting waits for the device list (CABLE Input), see refresh_devices.
            a.refresh_devices(false);
        });
        system::on_second_instance(|| post(|a| a.show_window()));
        install_tray_handlers();

        if !start_hidden {
            with(|a| a.show_window());
        }
        let _ = slint::run_event_loop_until_quit();
        with(|a| a.shutdown_blocking());
    }

    fn build_tray(muted: bool, always_on: bool) -> Option<Tray> {
        let menu = Menu::new();
        let open = MenuItem::with_id("open", "Öffnen", true, None);
        let always = CheckMenuItem::with_id("always_on", "Always-On (bei Bedarf empfangen)", true, always_on, None);
        let connect = MenuItem::with_id("connect", "Verbinden", true, None);
        let mute = CheckMenuItem::with_id("mute", "Stumm", true, muted, None);
        let quit = MenuItem::with_id("quit", "Beenden", true, None);
        menu.append_items(&[&open, &always, &connect, &mute, &PredefinedMenuItem::separator(), &quit]).ok()?;
        let icon = tray_icon::Icon::from_rgba(icon_rgba(32), 32, 32).ok()?;
        let tray = TrayIconBuilder::new()
            .with_tooltip("Toaster Mic")
            .with_icon(icon)
            .with_menu(Box::new(menu.clone()))
            .with_menu_on_left_click(false)
            .build()
            .ok()?;
        Some(Tray { icon: tray, menu, always_on_shown: true, mute, always_on: always, connect })
    }

    fn install_tray_handlers() {
        MenuEvent::set_event_handler(Some(|event: MenuEvent| {
            let id = event.id.0.clone();
            post(move |a| match id.as_str() {
                "open" => a.show_window(),
                "connect" => a.toggle_connection(),
                "always_on" => {
                    let v = !a.settings.always_on;
                    a.set_always_on(v);
                }
                "mute" => {
                    let m = !a.settings.muted;
                    a.set_muted(m);
                    a.ui.set_muted(m);
                }
                "quit" => a.quit(),
                _ => {}
            });
        }));
        TrayIconEvent::set_event_handler(Some(|event: TrayIconEvent| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                post(|a| a.show_window());
            }
        }));
    }

    fn valid_host(h: Ipv4Addr) -> bool {
        !h.is_unspecified() && !h.is_broadcast() && !h.is_multicast()
    }

    fn gain_text(v: f64) -> String {
        if v <= 0.0 {
            return "0 %".into();
        }
        let db = 20.0 * (v / 100.0).log10();
        let db = if db.abs() < 0.05 { "0 dB".to_string() } else { format!("{db:+.1} dB").replace('.', ",") };
        format!("{v:.0} % · {db}")
    }

    impl App {
        fn show_window(&mut self) {
            if self.ui.window().is_visible() {
                return;
            }
            let _ = self.ui.show();
            system::apply_window_icons();
            self.refresh_ui();
            self.ui_timer.start(TimerMode::Repeated, Duration::from_millis(150), || {
                with(|a| a.refresh_ui());
            });
        }

        fn hide_window(&mut self) {
            // Rendering stops entirely while only the tray icon is visible.
            self.ui_timer.stop();
            self.ui.set_settings_page(false);
            self.save();
        }

        fn quit(&mut self) {
            self.quitting = true;
            self.ui_timer.stop();
            let _ = self.ui.hide();
            let _ = slint::quit_event_loop();
        }

        fn shutdown_blocking(&mut self) {
            if let Some(r) = self.receiver.take() {
                self.remember_wake_counter_of(&r);
                self.receiver = Some(r);
            }
            self.save();
            self.monitor = None;
            self.link = None; // tells the phone
            if let Some(r) = self.receiver.take() {
                let done = r.shutdown();
                let deadline = std::time::Instant::now() + Duration::from_millis(1500);
                while !done.is_finished() && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }

        fn save(&mut self) {
            self.settings.host = self.ui.get_host().trim().to_string();
            self.settings.gain = self.ui.get_gain() as f64;
            self.settings.save();
        }

        fn set_gain(&mut self, v: f64) {
            self.settings.gain = v;
            self.ui.set_gain_text(gain_text(v).into());
            if let Some(r) = &self.receiver {
                r.set_gain(v as f32 / 100.0);
            }
        }

        fn set_muted(&mut self, m: bool) {
            self.settings.muted = m;
            if let Some(r) = &self.receiver {
                r.set_muted(m);
            }
            if let Some(t) = &self.tray {
                t.mute.set_checked(m);
            }
            self.settings.save();
        }

        fn set_busy(&mut self, busy: bool) {
            self.busy = busy;
            self.ui.set_busy(busy);
            self.update_connection_labels();
        }

        fn update_connection_labels(&mut self) {
            let connected = self.receiver.is_some();
            // Started by hand: the Always-On switch is not offered meanwhile.
            let manual = self.manual && (connected || self.busy);
            self.ui.set_connected(connected);
            self.ui.set_manual(manual);
            let ready = self.link_status() == Some(LinkStatus::Ready);
            if let Some(t) = &mut self.tray {
                if t.always_on_shown == manual {
                    let done = if manual { t.menu.remove(&t.always_on) } else { t.menu.insert(&t.always_on, 1) };
                    if done.is_ok() {
                        t.always_on_shown = !manual;
                    }
                }
                t.connect.set_text(if connected { "Trennen" } else { "Verbinden" });
                t.connect.set_enabled(!self.busy);
                t.always_on.set_checked(self.settings.always_on);
                let tip = match &self.receiver {
                    Some(r) if r.connected() => format!("Toaster Mic · verbunden mit {}", r.phone().ip()),
                    Some(_) => "Toaster Mic · sucht das Handy …".to_string(),
                    None if ready => "Toaster Mic · Always-On bereit".to_string(),
                    None if self.settings.always_on => "Toaster Mic · Always-On, Handy nicht bereit".to_string(),
                    None => "Toaster Mic".to_string(),
                };
                let _ = t.icon.set_tooltip(Some(tip));
            }
        }

        fn refresh_devices(&mut self, then_open_settings: bool) {
            std::thread::spawn(move || {
                let found = audio::render_endpoints().unwrap_or_default();
                post(move |a| {
                    a.devices = found;
                    let selected = a
                        .devices
                        .iter()
                        .find(|d| Some(&d.id) == a.settings.output.as_ref())
                        .or_else(|| a.devices.iter().find(|d| audio::is_cable_input(&d.name)))
                        .cloned();
                    a.settings.output = selected.as_ref().map(|d| d.id.clone());
                    a.ui.set_output_name(
                        selected.map_or("Audioziel in den Einstellungen auswählen.".into(), |d| d.name).into(),
                    );
                    if then_open_settings {
                        a.fill_settings_page();
                    } else if a.receiver.is_none() && !a.busy {
                        // First device list after the start.
                        if a.settings.always_on {
                            a.start_always_on();
                        } else if a.settings.auto_connect {
                            a.connect(true);
                        }
                    }
                });
            });
        }

        fn open_settings(&mut self) {
            if self.busy {
                return;
            }
            self.refresh_devices(true);
        }

        fn fill_settings_page(&mut self) {
            let names: Vec<SharedString> = self.devices.iter().map(|d| d.name.clone().into()).collect();
            let index = self.devices.iter().position(|d| Some(&d.id) == self.settings.output.as_ref()).map_or(-1, |i| i as i32);
            self.ui.set_devices(ModelRc::new(VecModel::from(names)));
            self.ui.set_device_index(index);
            self.ui.set_port(self.settings.port.to_string().into());
            self.ui.set_buffer_index(self.settings.buffer as i32);
            self.ui.set_noise_index(self.settings.noise as i32);
            self.ui.set_autostart(self.settings.autostart);
            self.ui.set_auto_connect(self.settings.auto_connect);
            self.ui.set_pairing_text(self.pairing_text().into());
            self.ui.set_settings_error("".into());
            self.ui.set_settings_page(true);
        }

        fn pairing_text(&self) -> String {
            match &self.settings.pairing {
                Some(p) if p.acked => "Mit dem Handy gekoppelt".into(),
                _ => "Nicht gekoppelt".into(),
            }
        }

        fn save_settings_page(&mut self) {
            let port = match self.ui.get_port().trim().parse::<u16>() {
                Ok(p) if p >= 1024 => p,
                _ => {
                    self.ui.set_settings_error("Port: 1024–65535".into());
                    return;
                }
            };
            let index = self.ui.get_device_index();
            let Some(device) = (index >= 0).then(|| self.devices.get(index as usize)).flatten().cloned() else {
                self.ui.set_settings_error("Audioziel auswählen.".into());
                return;
            };
            let autostart = self.ui.get_autostart();
            if autostart != self.settings.autostart {
                if let Err(e) = system::set_autostart(autostart) {
                    self.ui.set_settings_error(format!("Autostart: {}", e.message()).into());
                    return;
                }
            }
            let buffer = self.ui.get_buffer_index().clamp(0, 3) as usize;
            let noise = self.ui.get_noise_index().clamp(0, 2) as u8;
            // Port, audio target, buffer and noise apply to a new receiver.
            let changed = port != self.settings.port
                || Some(&device.id) != self.settings.output.as_ref()
                || buffer != self.settings.buffer
                || noise != self.settings.noise;
            self.settings.port = port;
            self.settings.output = Some(device.id.clone());
            self.settings.buffer = buffer;
            self.settings.noise = noise;
            self.settings.autostart = autostart;
            self.settings.auto_connect = self.ui.get_auto_connect();
            self.ui.set_output_name(device.name.into());
            self.save();
            self.ui.set_settings_page(false);
            if let (Some(l), Ok(ip)) = (&self.link, self.settings.host.parse::<Ipv4Addr>()) {
                l.set_phone(SocketAddrV4::new(ip, self.settings.port));
            }
            if changed && self.receiver.is_some() {
                self.reconnect = self.manual;
                self.disconnect();
            }
        }

        /// Removes the pairing on both devices and switches Always-On off.
        fn unpair(&mut self) {
            let secret = self.settings.pairing.as_ref().and_then(|p| p.secret_bytes());
            self.set_always_on(false);
            if let (Some(secret), Ok(ip)) = (secret, self.settings.host.parse::<Ipv4Addr>()) {
                link::send_unpair(SocketAddrV4::new(ip, self.settings.port), &secret);
            }
            self.settings.pairing = None;
            self.settings.save();
            self.ui.set_pairing_text(self.pairing_text().into());
        }

        fn ensure_pairing(&mut self) -> &Pairing {
            if self.settings.pairing.as_ref().and_then(|p| p.secret_bytes()).is_none() {
                self.settings.pairing = Some(Pairing::generate());
                self.settings.save();
            }
            self.settings.pairing.as_ref().unwrap()
        }

        fn link_status(&self) -> Option<LinkStatus> {
            self.link.as_ref().map(|l| l.status())
        }

        /// The permanent switch (main page and tray).
        fn set_always_on(&mut self, on: bool) {
            self.ui.set_always_on(on);
            if on == self.settings.always_on {
                return;
            }
            self.settings.always_on = on;
            self.save();
            if on {
                self.start_always_on();
            } else {
                self.retry_timer.stop();
                self.linger_timer.stop();
                self.monitor = None;
                self.link = None; // tells the phone
                self.mic_in_use = false;
                self.held = false;
                self.auto_error = None;
                if self.receiver.is_none() && !self.busy {
                    self.ui.set_status("Bereit".into());
                }
                self.update_auto();
            }
            self.update_connection_labels();
        }

        /// Always-On: keep contact with the phone and watch for programs that
        /// use the virtual microphone. Audio runs only while one does.
        fn start_always_on(&mut self) {
            self.start_link();
            if self.monitor.is_none() {
                match monitor::watch(|in_use| post(move |a| a.on_mic(in_use))) {
                    Ok(m) => self.monitor = Some(m),
                    Err(e) => self.auto_error = Some(format!("Mikrofonnutzung nicht erkennbar: {}", e.message())),
                }
            }
            self.update_auto();
        }

        fn start_link(&mut self) {
            if self.link.is_some() {
                return;
            }
            let pairing = self.ensure_pairing().clone();
            let (Some(secret), Ok(ip)) = (pairing.secret_bytes(), self.settings.host.trim().parse::<Ipv4Addr>()) else {
                return; // no valid address yet, see host_edited
            };
            if !valid_host(ip) {
                return;
            }
            let config = LinkConfig {
                phone: SocketAddrV4::new(ip, self.settings.port),
                secret,
                bind_port: toaster_core::wire::ANNOUNCE_PORT,
                announce_counter: pairing.announce_counter,
                paired: pairing.acked,
                name: system::computer_name(),
            };
            match Link::start(config, |e| post(move |a| a.on_link(e))) {
                Ok(l) => {
                    self.link = Some(l);
                    self.report_demand();
                }
                Err(e) => {
                    self.auto_error = Some(format!("Netzwerk: {e}"));
                    self.retry_later();
                }
            }
        }

        /// Tells the phone whether the microphone is needed here: a program
        /// records, or the user connected by hand.
        fn report_demand(&self) {
            if let Some(l) = &self.link {
                l.set_demand(self.mic_in_use || self.manual);
            }
        }

        /// A program started or stopped recording from CABLE Output.
        fn on_mic(&mut self, in_use: bool) {
            if !self.settings.always_on {
                return;
            }
            self.mic_in_use = in_use;
            if !in_use {
                self.held = false;
            }
            self.report_demand();
            self.update_auto();
        }

        fn on_link(&mut self, event: LinkEvent) {
            if self.link.is_none() {
                return; // switched off meanwhile
            }
            match event {
                LinkEvent::Status(_) => {}
                LinkEvent::Paired => {
                    if let Some(p) = self.settings.pairing.as_mut() {
                        p.acked = true;
                    }
                    self.settings.save();
                    self.ui.set_pairing_text(self.pairing_text().into());
                }
                LinkEvent::Unpaired => {
                    self.settings.pairing = None;
                    self.ui.set_pairing_text(self.pairing_text().into());
                    self.set_always_on(false);
                    // Also ends a connection made by hand; it would only search from now on.
                    self.disconnect();
                    if self.busy {
                        self.unpaired = true; // shown once disconnected
                    } else {
                        self.ui.set_status(UNPAIRED_TEXT.into());
                    }
                    return;
                }
                LinkEvent::Address(addr) => {
                    self.settings.port = addr.port();
                    self.adopt_host(*addr.ip());
                    self.settings.save();
                    if let Some(r) = self.receiver.as_ref().filter(|r| !self.manual && !r.connected()) {
                        r.set_phone(addr);
                    }
                }
                LinkEvent::AnnounceCounter(c) => {
                    if let Some(p) = self.settings.pairing.as_mut() {
                        p.announce_counter = c;
                    }
                    self.settings.save();
                }
            }
            self.update_auto();
        }

        /// Always-On: starts and stops the receiver so that audio runs exactly
        /// while both sides have Always-On and a program uses the microphone.
        /// A manual connection is left alone.
        fn update_auto(&mut self) {
            if self.quitting || self.busy {
                return; // runs again when the current step is done
            }
            if self.settings.always_on && self.link.is_none() {
                self.start_link();
            }
            let status = self.link_status();
            if self.receiver.is_some() {
                if self.manual {
                    return;
                }
                let refused = !matches!(status, Some(LinkStatus::Ready | LinkStatus::Unreachable));
                if refused || self.held {
                    self.disconnect();
                } else if self.mic_in_use {
                    self.linger_timer.stop();
                } else if !self.linger_timer.running() {
                    self.linger_timer.start(TimerMode::SingleShot, LINGER, || {
                        with(|a| {
                            if !a.mic_in_use && !a.manual && !a.busy {
                                a.disconnect();
                            }
                        });
                    });
                }
                return;
            }
            if self.mic_in_use && !self.held && status == Some(LinkStatus::Ready) && !self.retry_timer.running() {
                self.connect(false);
            }
            if self.settings.always_on && self.receiver.is_none() && !self.busy {
                self.ui.set_status(self.always_on_text().into());
                self.ui.set_stats("Keine Übertragung".into());
            }
        }

        /// Status line while Always-On is on and no audio runs.
        fn always_on_text(&self) -> String {
            if let Some(e) = &self.auto_error {
                return e.clone();
            }
            let host = &self.settings.host;
            let paired = self.settings.pairing.as_ref().is_some_and(|p| p.acked);
            match self.link_status() {
                None => "Gültige Handy-IP eingeben.".into(),
                Some(LinkStatus::Unreachable) if paired => {
                    format!("Always-On · suche das Handy ({host}) … Ist Always-On am Handy an?")
                }
                Some(LinkStatus::Unreachable) => {
                    format!("Always-On · warte auf das Handy ({host}). Always-On auch am Handy einschalten.")
                }
                Some(LinkStatus::Asking) => "Das Handy fragt nach: Bitte diesen PC in der Handy-App zulassen.".into(),
                Some(LinkStatus::Denied) => "Am Handy abgelehnt. Always-On hier aus- und wieder einschalten, um neu zu fragen.".into(),
                Some(LinkStatus::Blocked) => "Dieser PC ist am Handy pausiert (Gekoppelte PCs · Darf das Mikrofon einschalten).".into(),
                Some(LinkStatus::Taken) => "Ein anderer PC nutzt gerade das Handy-Mikrofon · geht hier weiter, sobald er fertig ist.".into(),
                Some(LinkStatus::PhoneOff) => "Am Handy ist Always-On aus. Dort einschalten.".into(),
                Some(LinkStatus::Paused) => "Am Handy gestoppt · startet wieder, wenn ein Programm das Mikrofon neu öffnet.".into(),
                Some(LinkStatus::Ready) if self.held => "Getrennt · startet wieder, wenn ein Programm das Mikrofon neu öffnet.".into(),
                Some(LinkStatus::Ready) => "Always-On bereit · startet, sobald ein Programm das Mikrofon nutzt.".into(),
            }
        }

        fn retry_later(&mut self) {
            self.retry_timer.start(TimerMode::SingleShot, RETRY_DELAY, || {
                with(|a| {
                    a.auto_error = None;
                    a.update_auto();
                });
            });
        }

        /// The newest phone address always replaces the stored one.
        fn adopt_host(&mut self, ip: Ipv4Addr) {
            let host = ip.to_string();
            if self.settings.host != host {
                self.settings.host = host.clone();
                self.ui.set_host(host.into());
                self.settings.save();
            }
        }

        /// IP field edited: store it right away; Always-On talks to the new
        /// address without reconnecting.
        fn host_edited(&mut self, text: &str) {
            let text = text.trim();
            self.settings.host = text.to_string();
            self.settings.save();
            let Some(ip) = text.parse::<Ipv4Addr>().ok().filter(|ip| valid_host(*ip)) else { return };
            let addr = SocketAddrV4::new(ip, self.settings.port);
            if let Some(l) = &self.link {
                l.set_phone(addr);
            }
            if let Some(r) = self.receiver.as_ref().filter(|_| !self.manual) {
                r.set_phone(addr);
            }
            self.update_auto();
        }

        /// The button: start or stop by hand, also while Always-On is on.
        fn toggle_connection(&mut self) {
            if self.busy {
                return;
            }
            if self.receiver.is_some() {
                self.held = self.settings.always_on && self.mic_in_use;
                self.disconnect();
            } else {
                self.connect(true);
            }
        }

        fn connect(&mut self, manual: bool) {
            let host_text = self.ui.get_host().trim().to_string();
            let host: Ipv4Addr = match host_text.parse() {
                Ok(h) if valid_host(h) => h,
                _ => {
                    self.start_failed(manual, "Gültige Handy-IP eingeben.".into());
                    return;
                }
            };
            let Some(device) = self.settings.output.clone() else {
                self.start_failed(manual, "In den Einstellungen CABLE Input auswählen.".into());
                return;
            };
            self.auto_error = None;
            if manual {
                self.held = false;
                self.retry_timer.stop();
            }
            // Only Always-On may start the microphone of the phone; otherwise it
            // has to be started there by hand.
            let secret = self.settings.pairing.as_ref().filter(|p| p.acked && self.settings.always_on).and_then(|p| p.secret_bytes());
            let wake = secret.map(|secret| {
                let p = self.settings.pairing.as_mut().unwrap();
                // Counters only grow, also after a crash: never below the clock.
                let counter = toaster_core::wire::next_counter(p.counter);
                p.counter = counter + 1000;
                WakeConfig { secret, counter }
            });
            let config = Config {
                host,
                port: self.settings.port,
                target_ms: self.settings.buffer_ms(),
                gain: self.settings.gain as f32 / 100.0,
                muted: self.settings.muted,
                wake,
                studio: Some(Box::new(Studio::new(NoiseLevel::from_index(self.settings.noise)))),
                persistent: !manual,
            };
            self.settings.host = host_text;
            self.settings.save();
            self.ui.set_status(if manual { "Verbinde …" } else { "Always-On · starte das Handy-Mikrofon …" }.into());
            self.manual = manual;
            match &self.link {
                // By hand: also while another PC has the microphone.
                Some(l) if manual => l.renew_demand(),
                _ => {}
            }
            self.set_busy(true);
            std::thread::spawn(move || {
                let result = Receiver::start(config, audio::output_factory(device));
                post(move |a| a.on_started(result));
            });
        }

        fn start_failed(&mut self, manual: bool, message: String) {
            self.ui.set_status(message.clone().into());
            if !manual {
                self.auto_error = Some(message);
                self.retry_later();
            }
        }

        fn on_started(&mut self, result: std::io::Result<Receiver>) {
            match result {
                Ok(r) if self.quitting => {
                    let _ = r.shutdown();
                }
                Ok(r) => {
                    self.seen_phone = Some(*r.phone().ip());
                    self.receiver = Some(r);
                    self.tick_timer.start(TimerMode::Repeated, Duration::from_secs(1), || {
                        with(|a| a.background_tick());
                    });
                }
                Err(e) => {
                    let manual = std::mem::take(&mut self.manual);
                    self.report_demand();
                    self.start_failed(manual, e.to_string());
                }
            }
            self.set_busy(false);
            self.refresh_ui();
            // The demand or a switch may have changed while starting.
            if self.receiver.is_some() {
                self.update_auto();
            }
        }

        fn disconnect(&mut self) {
            let Some(r) = self.receiver.take() else { return };
            self.remember_wake_counter_of(&r);
            self.tick_timer.stop();
            self.retry_timer.stop();
            self.linger_timer.stop();
            self.set_busy(true);
            self.ui.set_status("Trenne …".into());
            let done = r.shutdown();
            std::thread::spawn(move || {
                let _ = done.join();
                post(|a| {
                    a.manual = false;
                    a.report_demand();
                    a.set_busy(false);
                    let unpaired = std::mem::take(&mut a.unpaired);
                    a.ui.set_status(if unpaired { UNPAIRED_TEXT } else { "Getrennt" }.into());
                    a.ui.set_stats("Keine Übertragung".into());
                    a.ui.set_details("".into());
                    a.ui.set_meter(0.0);
                    if a.quitting {
                        return;
                    }
                    if std::mem::take(&mut a.reconnect) {
                        a.connect(true);
                    } else {
                        a.update_auto();
                    }
                });
            });
        }

        /// Keep the next unused WAKE counter, so retries are never repeated.
        fn remember_wake_counter_of(&mut self, r: &Receiver) {
            let Some(next) = r.next_wake_counter() else { return };
            if let Some(p) = self.settings.pairing.as_mut() {
                if next > p.counter {
                    p.counter = next;
                    self.settings.save();
                }
            }
        }

        /// Runs once per second while a receiver exists, also with the window hidden.
        fn background_tick(&mut self) {
            let Some(r) = &self.receiver else { return };
            let failed = r.failed();
            let phone = *r.phone().ip();
            // The receiver found the phone under a new address: keep it.
            if self.seen_phone != Some(phone) {
                self.seen_phone = Some(phone);
                if !self.manual {
                    self.adopt_host(phone);
                }
            }
            if failed && !self.manual {
                self.disconnect(); // starts again while the demand lasts
                return;
            }
            self.update_connection_labels();
        }

        fn refresh_ui(&mut self) {
            let Some(r) = &self.receiver else {
                self.update_connection_labels();
                return;
            };
            let s = r.snapshot();
            // The phone says why it does not start.
            let refused = matches!(
                self.link_status(),
                Some(LinkStatus::Asking | LinkStatus::Denied | LinkStatus::Taken | LinkStatus::Blocked | LinkStatus::Paused)
            );
            self.ui.set_status(if refused && !r.connected() { self.always_on_text() } else { r.status() }.into());
            self.ui.set_stats(format!("Puffer {} ms · Ziel {} ms", s.stats.buffered_ms, s.target_ms).into());
            self.ui.set_details(
                format!(
                    "Pakete {} · Fehlend {} · Zu spät {} · Neusynchronisiert {} · In Sprechpausen gekürzt {} ms",
                    s.stats.received, s.stats.lost, s.stats.late, s.stats.resyncs, s.trimmed_ms
                )
                .into(),
            );
            self.ui.set_meter(s.peak as f32 / 32768.0);
            self.update_connection_labels();
        }
    }
}
